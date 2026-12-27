//! One seed policy per path across every role sharing a config root.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{
    agent_format_is_codex_json, content_role_agent, expand_content_roles, private_seed_files,
    resolve_active_agent, AgentConfigMount, Credential, LaunchDeclaration,
};
use crate::migrations::v033_isolate_sandbox_content::{canonical_expected_path, ContentRoot};
use crate::session::config::SessionConfig;

/// What Hermes' own projections seed, which its row does not list. Its skill
/// controls go under `skills`.
const HERMES_PROJECTIONS: &[&str] = &[
    "skills",
    "plugins",
    "projects.db",
    "workspace/meetings/nodes.json",
];

/// Two roles sharing a config root seed one path differently.
#[derive(Debug, thiserror::Error)]
#[error(
    "sandbox config root {root} is shared by {first} and {second}, which seed {path} differently: \
     {first} {first_policy}, {second} {second_policy}; give one of them its own directory in \
     session.agent_config_dir"
)]
pub(crate) struct SeedConflict {
    root: String,
    path: String,
    first: String,
    first_policy: String,
    second: String,
    second_policy: String,
}

/// The role whose copy of a file is in a store with home paths rewritten under
/// `keys`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SeededFile {
    pub(super) role: String,
    pub(super) keys: BTreeSet<String>,
}

pub(crate) type SeededFiles = BTreeMap<PathBuf, SeededFile>;
/// Copied files and directories in order, with the rewrite that changed one.
pub(crate) type SeedCopies = Vec<(PathBuf, Option<SeededFile>)>;
pub(crate) type SeedRecorder = Rc<RefCell<SeedCopies>>;

/// Each copy replaces what `seeded` says of its path and any below it.
pub(crate) fn apply_copies(seeded: &mut SeededFiles, copies: &SeedCopies) {
    for (path, rewritten) in copies {
        seeded.retain(|file, _| !file.starts_with(path));
        if let Some(rewritten) = rewritten {
            seeded.insert(path.clone(), rewritten.clone());
        }
    }
}

/// What a role writes at a path and when it writes it again.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum SeedKind {
    File {
        preserve: bool,
    },
    /// Copied once. Without `links`, a top-level link out of the directory is
    /// left out.
    Dir {
        links: bool,
    },
    /// A file a role's configuration names, kept once present like a preserved
    /// one.
    Resource,
    /// Codex's `config.toml`: refreshed around the hook trust the sandbox wrote.
    CodexConfig,
    Content(&'static str),
    /// A credential or other file only `tool` may seed.
    Private(&'static str),
}

impl SeedKind {
    fn agrees(self, other: Self) -> bool {
        self == other
            || matches!(
                (self, other),
                (Self::Resource, Self::File { preserve: true })
                    | (Self::File { preserve: true }, Self::Resource)
            )
    }
}

impl fmt::Display for SeedKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::File { preserve: true } => "copies it once and keeps the sandbox's copy",
            Self::File { preserve: false } => "refreshes it from the host at every start",
            Self::Dir { links: true } => "copies it as a directory",
            Self::Dir { links: false } => {
                "copies it as a directory its configuration names, without following links out of it"
            }
            Self::Resource => {
                "copies it once because its configuration names it and keeps the sandbox's copy"
            }
            Self::CodexConfig => {
                "refreshes it from the host at every start and keeps the sandbox's hook trust"
            }
            Self::Content(_) => "seeds it with AoE's own content",
            Self::Private(_) => "manages it itself",
        })
    }
}

struct Difference {
    path: String,
    mine: String,
    theirs: String,
}

/// The paths one row seeds. `paths` fold case, as a case-insensitive filesystem
/// does, so no spelling reaches another role's credential, and hold every
/// spelling listed. `rewrites` keep theirs, because the copy rewrites only a
/// file spelled as declared.
struct Claims {
    paths: BTreeMap<PathBuf, BTreeMap<String, SeedKind>>,
    rewrites: BTreeMap<PathBuf, BTreeSet<String>>,
}

fn fold(name: &str) -> PathBuf {
    PathBuf::from(name.to_ascii_lowercase())
}

impl Claims {
    fn of(row: &AgentConfigMount) -> Self {
        let mut paths = BTreeMap::<_, BTreeMap<_, _>>::new();
        let mut claim = |name: &str, kind| {
            let spellings = paths.entry(fold(name)).or_default();
            spellings.insert(name.to_owned(), kind);
        };
        for name in &row.copy_files {
            let preserve = row.preserve_files.contains(name);
            let codex = name == "config.toml" && agent_format_is_codex_json(row.tool_name);
            claim(
                name,
                if codex {
                    SeedKind::CodexConfig
                } else {
                    SeedKind::File { preserve }
                },
            );
        }
        for name in &row.copy_dirs {
            claim(name, SeedKind::Dir { links: true });
        }
        for (name, content) in row.seed_files.iter().chain(&row.home_seed_files) {
            claim(name, SeedKind::Content(content));
        }
        let projections = if row.tool_name == "hermes" {
            HERMES_PROJECTIONS
        } else {
            &[]
        };
        for name in private_seed_files(row.tool_name)
            .iter()
            .chain(
                row.credential_pairs
                    .iter()
                    .flat_map(|(data, key)| [data, key]),
            )
            .chain(row.sqlite_seed_files)
            .chain(projections)
            .copied()
            .chain(row.credential.map(Credential::file))
        {
            claim(name, SeedKind::Private(row.tool_name));
        }
        let rewrites = row
            .rewrite_home_paths
            .iter()
            .flat_map(|rewrite| {
                rewrite.files.iter().map(|name| {
                    let keys = rewrite.keys.iter().cloned().collect();
                    (PathBuf::from(name), keys)
                })
            })
            .collect();
        Self { paths, rewrites }
    }

    /// `own`, a row's claims, narrowed to the one path its configuration names
    /// at `relative`; `None` when the row lists that path.
    fn named(mut own: Self, relative: &Path, kind: SeedKind) -> Option<Self> {
        let name = relative.to_string_lossy().into_owned();
        if own.covers(&fold(&name)) {
            return None;
        }
        own.paths = BTreeMap::from([(fold(&name), BTreeMap::from([(name, kind)]))]);
        Some(own)
    }

    /// The path above `path` this row seeds whole.
    fn directory_over(&self, path: &Path) -> Option<&str> {
        path.ancestors()
            .skip(1)
            .find_map(|parent| self.paths.get(parent)?.keys().next())
            .map(String::as_str)
    }

    fn covers(&self, path: &Path) -> bool {
        self.paths.contains_key(path) || self.directory_over(path).is_some()
    }

    /// The declared rewrites of files these claims copy, spelled as copied. No
    /// other declaration changes the store.
    fn applied_rewrites(&self) -> impl Iterator<Item = (&PathBuf, &BTreeSet<String>)> {
        self.rewrites.iter().filter(|(file, _)| {
            let mut copied = self.paths.values().flat_map(BTreeMap::keys);
            copied.any(|name| file.starts_with(name))
        })
    }

    fn rewrites_within(&self, path: &Path) -> bool {
        self.applied_rewrites()
            .any(|(file, _)| fold(&file.to_string_lossy()).starts_with(path))
    }

    fn difference(&self, other: &Self) -> Option<Difference> {
        self.one_way(other).or_else(|| {
            let found = other.one_way(self)?;
            Some(Difference {
                path: found.path,
                mine: found.theirs,
                theirs: found.mine,
            })
        })
    }

    fn one_way(&self, other: &Self) -> Option<Difference> {
        for (path, mine) in &self.paths {
            let theirs = other.paths.get(path);
            if theirs == Some(mine) {
                continue;
            }
            // One file to a case-insensitive filesystem, yet a rewrite applies
            // under one of two spellings only.
            let rewritten = self.rewrites_within(path) || other.rewrites_within(path);
            let directory = other.directory_over(path);
            for (name, kind) in mine {
                let found = match theirs {
                    Some(theirs) => theirs.iter().find_map(|(spelled, theirs)| {
                        if !kind.agrees(*theirs) {
                            return Some(theirs.to_string());
                        }
                        (rewritten && spelled != name).then(|| format!("spells it {spelled}"))
                    }),
                    None => directory
                        .map(|directory| format!("seeds the whole {directory} directory once")),
                };
                if let Some(theirs) = found {
                    return Some(Difference {
                        path: name.clone(),
                        mine: kind.to_string(),
                        theirs,
                    });
                }
            }
        }
        self.applied_rewrites().find_map(|(path, keys)| {
            let theirs = match other.rewrites.get(path) {
                Some(theirs) if theirs == keys => return None,
                Some(_) => "rewrites home paths under other keys",
                None => "copies it without that rewrite",
            };
            let name = path.to_string_lossy();
            other.covers(&fold(&name)).then(|| Difference {
                path: name.into_owned(),
                mine: "rewrites home paths in it".into(),
                theirs: theirs.into(),
            })
        })
    }
}

/// The rows of every role on one config root, checked to seed no path two ways,
/// so neither the role seeding first nor the one launching decides the store.
#[derive(Default)]
pub(crate) struct SeedRows {
    host: PathBuf,
    store: PathBuf,
    rows: Vec<AgentConfigMount>,
    /// Roles joining a store already certified for others.
    added: BTreeSet<String>,
    /// Roles that store is certified for whose agent left the root. Their rows
    /// are compared with `added` ones only, over the paths the store holds.
    left: BTreeSet<String>,
    /// The rewritten copies the store's certificate records.
    seeded: SeededFiles,
}

impl SeedRows {
    /// The rows of `root`: a role takes the first of `declarations` launching
    /// its agent, else the declaration its agent would launch with. `certified`
    /// names the roles an existing store was seeded for and the copies they rewrote.
    pub(crate) fn resolve(
        root: &ContentRoot,
        declarations: &[&LaunchDeclaration],
        certified: Option<(&[String], &SeededFiles)>,
        home: &Path,
        session: &SessionConfig,
    ) -> Result<Self> {
        let mut decided = Vec::new();
        for declaration in declarations {
            let command = declaration.command.as_deref();
            let Some(agent) = resolve_active_agent(&declaration.tool, command, session) else {
                continue;
            };
            let rows = declaration.rows();
            decided.extend(rows.iter().filter(|r| r.tool_name == agent.name).cloned());
        }
        let mut seeds = Self::checked(root, &decided, home, session)?;
        if let Some((certified, seeded)) = certified {
            seeds.seeded.clone_from(seeded);
            seeds.join(certified, session)?;
        }
        Ok(seeds)
    }

    /// Compare the roles joining a store with those that left it.
    fn join(&mut self, certified: &[String], session: &SessionConfig) -> Result<()> {
        let current: BTreeSet<_> = self
            .rows
            .iter()
            .map(|r| r.container_suffix.clone())
            .collect();
        let certified: BTreeSet<_> = certified.iter().cloned().collect();
        self.added = current.difference(&certified).cloned().collect();
        if self.added.is_empty() {
            return Ok(());
        }
        self.left = certified.difference(&current).cloned().collect();
        let left: Vec<_> = self
            .left
            .iter()
            .filter_map(|role| declared_row(role, session))
            .collect();
        for former in &left {
            for row in self.rows.iter().filter(|row| self.compared(row, former)) {
                if let Some(found) = self.claims(row).difference(&self.claims(former)) {
                    return Err(conflict(&self.host, row, former, found).into());
                }
            }
        }
        self.rows.extend(left);
        for row in self.rows.iter().filter(|row| self.added(row)) {
            self.check_seeded(row, &self.claims(row))?;
        }
        Ok(())
    }

    /// Refuse `own`, claims of the added `mount`, over a file the store keeps
    /// from another role that rewrote it under other keys. The rows cannot tell:
    /// that role's configuration may no longer name the file it copied.
    fn check_seeded(&self, mount: &AgentConfigMount, own: &Claims) -> Result<()> {
        for (file, seeded) in &self.seeded {
            let path = fold(&file.to_string_lossy());
            let writer = self.rows.iter().find(|r| r.container_suffix == seeded.role);
            // Its row was compared already.
            let listed = writer.is_some_and(|row| !self.left(row) && self.lists(row, file));
            let refreshed = self.host.join(file).is_file()
                && own.paths.get(&path).is_some_and(|spellings| {
                    spellings.values().any(|kind| {
                        matches!(
                            kind,
                            SeedKind::File { preserve: false } | SeedKind::CodexConfig
                        )
                    })
                });
            let mut applied = own.applied_rewrites();
            let keys = applied
                .find(|(name, _)| *name == file)
                .map(|(_, keys)| keys);
            if seeded.role == mount.container_suffix
                || listed
                || refreshed
                || !own.covers(&path)
                || keys == Some(&seeded.keys)
                || self.store.join(file).symlink_metadata().is_err()
            {
                continue;
            }
            let policy = match keys {
                Some(_) => "rewrites home paths under other keys",
                None => "copies it without that rewrite",
            };
            return Err(SeedConflict {
                root: self.host.display().to_string(),
                path: file.display().to_string(),
                first: role(mount),
                first_policy: policy.into(),
                second: writer.map_or_else(|| seeded.role.clone(), role),
                second_policy: "rewrote home paths in it and left it in the store".into(),
            }
            .into());
        }
        Ok(())
    }

    /// The rows of the root a launch of `mount` refreshes from `host`.
    pub(super) fn for_mount(
        mount: &AgentConfigMount,
        host: &Path,
        store: &Path,
        home: &Path,
        session: &SessionConfig,
    ) -> Result<Self> {
        let root = ContentRoot {
            path: store.to_path_buf(),
            host: canonical_expected_path(host)?,
            roles: vec![mount.container_suffix.clone()],
        };
        Self::checked(&root, std::slice::from_ref(mount), home, session)
    }

    fn checked(
        root: &ContentRoot,
        decided: &[AgentConfigMount],
        home: &Path,
        session: &SessionConfig,
    ) -> Result<Self> {
        let mut roots = [root.clone()];
        expand_content_roles(&mut roots, home, session)?;
        let mut rows: Vec<AgentConfigMount> = Vec::new();
        for role in &roots[0].roles {
            let of_role = |row: &&AgentConfigMount| row.container_suffix == *role;
            let row = decided
                .iter()
                .find(of_role)
                .cloned()
                .or_else(|| declared_row(role, session));
            rows.extend(row);
        }
        let host = root.host.clone();
        let claims: Vec<Claims> = rows.iter().map(Claims::of).collect();
        for (index, first) in claims.iter().enumerate() {
            for (offset, second) in claims[index + 1..].iter().enumerate() {
                if let Some(found) = first.difference(second) {
                    let second = &rows[index + 1 + offset];
                    return Err(conflict(&host, &rows[index], second, found).into());
                }
            }
        }
        // These only withhold host entries, so every role honours them all.
        let union = |list: fn(&AgentConfigMount) -> &Vec<String>| -> Vec<String> {
            let all: BTreeSet<_> = rows.iter().flat_map(list).cloned().collect();
            all.into_iter().collect()
        };
        let markers = union(|row| &row.host_process_markers);
        let native = union(|row| &row.native_state_paths);
        for row in &mut rows {
            row.host_process_markers.clone_from(&markers);
            row.native_state_paths.clone_from(&native);
        }
        Ok(Self {
            host,
            store: root.path.clone(),
            rows,
            ..Self::default()
        })
    }

    pub(super) fn added(&self, mount: &AgentConfigMount) -> bool {
        self.added.contains(&mount.container_suffix)
    }

    pub(super) fn left(&self, mount: &AgentConfigMount) -> bool {
        self.left.contains(&mount.container_suffix)
    }

    fn compared(&self, first: &AgentConfigMount, second: &AgentConfigMount) -> bool {
        match (self.left(first), self.left(second)) {
            (false, false) => first.container_suffix != second.container_suffix,
            (true, true) => false,
            (true, false) => self.added(second),
            (false, true) => self.added(first),
        }
    }

    /// What `row` lists; of a role that left, only what the store holds.
    fn claims(&self, row: &AgentConfigMount) -> Claims {
        let mut claims = Claims::of(row);
        if self.left(row) {
            let held = |name: &Path| self.store.join(name).symlink_metadata().is_ok();
            claims.paths.retain(|_, spellings| {
                spellings.retain(|name, _| held(Path::new(name)));
                !spellings.is_empty()
            });
            claims.rewrites.retain(|name, _| held(name));
        }
        claims
    }

    /// Whether another role seeds this root too, so a resource can conflict.
    pub(super) fn shared(&self) -> bool {
        self.rows.len() > 1
    }

    pub(super) fn rows(&self) -> &[AgentConfigMount] {
        &self.rows
    }

    /// Whether `mount`'s own row covers `relative`.
    pub(super) fn lists(&self, mount: &AgentConfigMount, relative: &Path) -> bool {
        self.claims(mount)
            .covers(&fold(&relative.to_string_lossy()))
    }

    /// Refuse a `kind` `mount`'s configuration names at `relative` when another
    /// role seeds that path differently.
    pub(super) fn admit_resource(
        &self,
        mount: &AgentConfigMount,
        relative: &Path,
        kind: SeedKind,
    ) -> Result<()> {
        let Some(own) = Claims::named(self.claims(mount), relative, kind) else {
            return Ok(());
        };
        for other in self.rows.iter().filter(|row| self.compared(mount, row)) {
            if let Some(found) = own.difference(&self.claims(other)) {
                return Err(conflict(&self.host, mount, other, found).into());
            }
        }
        if self.added(mount) {
            self.check_seeded(mount, &own)?;
        }
        Ok(())
    }
}

/// What each role's configuration names on one root, in one check of it.
#[derive(Default)]
pub(super) struct NamedResources {
    claims: RefCell<Vec<(AgentConfigMount, Claims)>>,
    /// Directories the store holds already.
    held: RefCell<Vec<(AgentConfigMount, PathBuf)>>,
}

impl NamedResources {
    /// Drop what an interrupted read of `mount`'s configuration named.
    pub(super) fn forget(&self, mount: &AgentConfigMount) {
        let other = |role: &AgentConfigMount| role.container_suffix != mount.container_suffix;
        self.claims.borrow_mut().retain(|(role, _)| other(role));
        self.held.borrow_mut().retain(|(role, _)| other(role));
    }

    /// Record that the store holds the directory `relative`, which `mount` would
    /// copy once and may not have copied.
    pub(super) fn hold(&self, mount: &AgentConfigMount, relative: &Path) {
        let mut held = self.held.borrow_mut();
        held.push((mount.clone(), relative.to_path_buf()));
    }

    /// Refuse a held path no other role accounts for: every role's claims have
    /// agreed by now, so one that covers it seeded it the same way.
    pub(super) fn check_held(&self, seeds: &SeedRows) -> Result<()> {
        let claims = self.claims.borrow();
        for (mount, relative) in self.held.borrow().iter() {
            let path = fold(&relative.to_string_lossy());
            let covers = |other: &AgentConfigMount, claims: &Claims| {
                seeds.compared(mount, other) && claims.covers(&path)
            };
            if seeds.rows.iter().any(|row| covers(row, &seeds.claims(row)))
                || claims.iter().any(|(role, claims)| covers(role, claims))
            {
                continue;
            }
            return Err(SeedConflict {
                root: seeds.host.display().to_string(),
                path: relative.display().to_string(),
                first: role(mount),
                first_policy: "would copy it from the host".into(),
                second: "an agent that used this session's store before".into(),
                second_policy: "left another copy there".into(),
            }
            .into());
        }
        Ok(())
    }

    /// Record what `mount`'s configuration names at `relative`, refusing it when
    /// another role's names that path too and seeds it differently.
    pub(super) fn admit(
        &self,
        seeds: &SeedRows,
        mount: &AgentConfigMount,
        relative: &Path,
        kind: SeedKind,
    ) -> Result<()> {
        let Some(own) = Claims::named(seeds.claims(mount), relative, kind) else {
            return Ok(());
        };
        let mut named = self.claims.borrow_mut();
        for (other, theirs) in named.iter().filter(|(row, _)| seeds.compared(mount, row)) {
            if let Some(found) = own.difference(theirs) {
                return Err(conflict(&seeds.host, mount, other, found).into());
            }
        }
        named.push((mount.clone(), own));
        Ok(())
    }
}

/// The row `role`'s agent would launch with.
fn declared_row(role: &str, session: &SessionConfig) -> Option<AgentConfigMount> {
    let agent = content_role_agent(role)?;
    let rows = LaunchDeclaration::resolve(agent, None, session).rows();
    rows.iter()
        .find(|row| row.container_suffix == role)
        .cloned()
}

fn role(row: &AgentConfigMount) -> String {
    format!("{} ({})", row.tool_name, row.container_suffix)
}

fn conflict(
    host: &Path,
    first: &AgentConfigMount,
    second: &AgentConfigMount,
    found: Difference,
) -> SeedConflict {
    SeedConflict {
        root: host.display().to_string(),
        path: found.path,
        first: role(first),
        first_policy: found.mine,
        second: role(second),
        second_policy: found.theirs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::v033_isolate_sandbox_content::{ensure_fresh_content, roots_ready};
    use crate::session::config::container_config::{
        agent_config_mounts, check_configured_resources, check_sandbox_seeds,
        refresh_agent_configs_for_instance, sandbox_content_roots, ContainerAgentSelection,
        CredentialFold,
    };

    const NO_REWRITE: &str = "rewrite_home_paths = { files = [], keys = [] }\n";

    fn take_over(tool: &str, dir: &str, lists: &str) {
        let id = format!("aoe.{tool}");
        let manifest = format!(
            "id = \"{id}\"\nname = \"Fixture\"\nversion = \"2.0.0\"\napi_version = 75\n\
             capabilities = [\"session.integration\"]\n[[agent_integrations]]\ntool = \"{tool}\"\n\
             command = \"{tool}-next\"\nprovider_versions = [\">=0.1.0\"]\n\
             [agent_integrations.launch]\n[[agent_integrations.sandbox_mounts]]\n\
             host_dir = \"{dir}\"\ncontainer_dir = \"{dir}\"\n{lists}"
        );
        crate::session::test_support::install_agent_plugin(&id, &manifest);
    }

    /// Claude and `other` on one host root holding `files`.
    fn share(
        home: &Path,
        other: &str,
        files: &[(&str, &str)],
    ) -> (PathBuf, crate::session::Config) {
        let host = home.join("shared");
        for (name, content) in files {
            let path = host.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let mut config = crate::session::Config::default();
        for tool in ["claude", other] {
            let dir = host.to_str().unwrap().to_owned();
            config.session.agent_config_dir.insert(tool.into(), dir);
        }
        (host, config)
    }

    fn launch(home: &Path, tool: &str, config: &crate::session::Config) -> Result<PathBuf> {
        let id = "00000000000000aa";
        let roots = sandbox_content_roots(tool, None, &config.session, home, id)?;
        let app = crate::session::get_app_dir()?;
        let selection = ContainerAgentSelection::new(tool, None);
        ensure_fresh_content(&app, home, id, selection, &roots, config, home)?;
        Ok(roots[0].path.clone())
    }

    #[test]
    #[serial_test::serial]
    fn a_path_two_roles_seed_differently_is_refused_before_any_copy() {
        const ANTIGRAVITY: &str = ".gemini/antigravity-cli";
        const HOME_SEED: &str =
            "home_seed_files = [{ name = \".claude.json\", seed = \"claude_onboarding\" }]";
        let claude = |lists: &str| ("claude", ".claude", format!("{lists}\n{NO_REWRITE}"));
        let plugins = "copy_dirs = [\"plugins\"]\n";
        let rewritten =
            "rewrite_home_paths = { files = [\"plugins/known.json\"], keys = [\"p\"] }\n";
        for ((tool, dir, lists), other, path) in [
            // preserve_files, copy_dirs, a file inside a copied directory
            (
                claude("copy_files = [\"settings.json\"]\npreserve_files = [\"settings.json\"]"),
                "antigravity",
                "settings.json",
            ),
            (
                claude("copy_dirs = [\"hooks.json\"]"),
                "antigravity",
                "hooks.json",
            ),
            (
                claude("copy_files = [\"plugins/a.json\"]"),
                "antigravity",
                "plugins/a.json",
            ),
            // rewrite_home_paths inside a directory the other role copies
            (
                ("antigravity", ANTIGRAVITY, format!("{plugins}{rewritten}")),
                "antigravity",
                "plugins/known.json",
            ),
            // private seeds, credential pairs, SQLite seeds, Hermes projections
            (
                claude("copy_files = [\"Antigravity-OAuth-Token\"]"),
                "antigravity",
                "Antigravity-OAuth-Token",
            ),
            (
                claude("copy_files = [\"auth.v2.key\"]"),
                "droid",
                "auth.v2.key",
            ),
            (
                claude("copy_files = [\"agent/agent.db\"]"),
                "omp",
                "agent/agent.db",
            ),
            (
                claude("copy_files = [\"plugins/a.json\"]"),
                "hermes",
                "plugins/a.json",
            ),
            (claude("copy_dirs = [\"skills\"]"), "hermes", "skills"),
            // Claude's credential and home seed, which Qwen's configuration names
            (claude(HOME_SEED), "qwen", ".credentials.json"),
            (claude(HOME_SEED), "qwen", ".claude.json"),
            // a file only the configuration names
            (
                claude("copy_files = [\"CLAUDE.md\"]\nfollow_imports_in = [\"CLAUDE.md\"]"),
                "antigravity",
                "antigravity-oauth-token",
            ),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            take_over(tool, dir, &lists);
            if tool == "antigravity" {
                // Leaves Claude's rows agreeing with every other list.
                let (tool, dir, lists) = claude(plugins);
                take_over(tool, dir, &lists);
            }
            let settings = format!(r#"{{"context":{{"fileName":"{path}"}}}}"#);
            let files = [
                ("CLAUDE.md", "@antigravity-oauth-token"),
                ("antigravity-oauth-token", "secret"),
                (".credentials.json", "secret"),
                (".claude.json", "{}"),
                ("settings.json", settings.as_str()),
            ];
            let (host, mut config) = share(&home, other, &files);
            let error = launch(&home, other, &config).expect_err(path);
            let found = error.downcast_ref::<SeedConflict>();
            let found = found.unwrap_or_else(|| panic!("{path}: {error:#}"));
            assert_eq!(found.path, path, "{found}");
            let message = found.to_string();
            let root = host.file_name().unwrap().to_str().unwrap();
            for part in ["claude (.claude)", other, root] {
                assert!(message.contains(part), "{message}");
            }
            // Following the message's advice launches: no store or journal is in the way.
            config.session.agent_config_dir.remove("claude");
            launch(&home, other, &config).unwrap_or_else(|error| panic!("{path}: {error:#}"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn agreeing_roles_share_a_root_until_a_refresh_would_overwrite_a_preserved_file() {
        let temporary = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = dirs::home_dir().unwrap();
        let lists = "copy_files = [\"settings.json\"]\ncopy_dirs = [\"plugins\"]\n\
             rewrite_home_paths = { files = [\"plugins/known.json\"], keys = [\"p\"] }\n";
        take_over("claude", ".claude", lists);
        take_over("antigravity", ".gemini/antigravity-cli", lists);
        let known = format!(r#"{{"p":"{}/x"}}"#, home.display());
        let files = [
            ("settings.json", "v1"),
            ("plugins/known.json", known.as_str()),
            ("plugins/.in_use", "host"),
        ];
        let (host, config) = share(&home, "antigravity", &files);
        let store = launch(&home, "antigravity", &config).unwrap();
        let read = |name: &str| std::fs::read_to_string(store.join(name)).unwrap();
        let refresh = |content: &str| {
            std::fs::write(host.join("settings.json"), content).unwrap();
            let id = store.file_name().unwrap().to_str().unwrap();
            let fold = CredentialFold::SeedOnly;
            refresh_agent_configs_for_instance(&config, id, "antigravity", None, fold, false);
        };
        assert_eq!(read("settings.json"), "v1");
        assert_eq!(read("plugins/known.json"), r#"{"p":"/root/x"}"#);

        // Antigravity's own copy also honours Claude's host process markers.
        std::fs::remove_dir_all(store.join("plugins")).unwrap();
        refresh("v2");
        assert_eq!(read("settings.json"), "v2");
        assert_eq!(read("plugins/known.json"), r#"{"p":"/root/x"}"#);
        assert!(!store.join("plugins/.in_use").exists());

        let preserved = format!("preserve_files = [\"settings.json\"]\n{lists}");
        take_over("claude", ".claude", &preserved);
        refresh("v3");
        assert_eq!(read("settings.json"), "v2");
    }

    #[test]
    #[serial_test::serial]
    fn a_rewrite_is_compared_only_where_its_role_copies_the_file() {
        const KNOWN: &str = "plugins/known_marketplaces.json";
        // Claude's lists, which inherit the bundled rewrite of files under
        // `plugins`; bundled Antigravity copies that directory.
        for (lists, refused) in [
            ("", false),
            ("copy_dirs = [\"Plugins\"]\n", false),
            ("copy_dirs = [\"plugins\"]\n", true),
            ("copy_dirs = [\"plugins\", \"Plugins\"]\n", true),
        ] {
            for tool in ["claude", "antigravity"] {
                let temporary = tempfile::tempdir().unwrap();
                let _reload = crate::plugin::ReloadRegistryOnDrop;
                let _environment =
                    crate::session::test_support::isolate_app_dir_at(temporary.path());
                let home = dirs::home_dir().unwrap();
                take_over("claude", ".claude", lists);
                let known = format!(r#"{{"installLocation":"{}/x"}}"#, home.display());
                let (_, config) = share(&home, "antigravity", &[(KNOWN, known.as_str())]);
                let launched = launch(&home, tool, &config);
                assert_eq!(launched.is_err(), refused, "{lists}{tool}: {launched:?}");
                match launched {
                    Ok(store) => {
                        let kept = std::fs::read_to_string(store.join(KNOWN)).unwrap();
                        assert_eq!(kept, known);
                    }
                    Err(error) => assert!(error.is::<SeedConflict>(), "{error:#}"),
                }
            }
        }
    }

    /// Only the check of configured resources sees that Claude copies the file.
    #[test]
    fn a_rewrite_of_a_file_only_its_configuration_names_is_compared() {
        let row = |tool: &str| {
            let mut rows = agent_config_mounts().iter();
            rows.find(|row| row.tool_name == tool).unwrap().clone()
        };
        let mut antigravity = row("antigravity");
        antigravity.preserve_files.push("hooks.json".into());
        for (file, refused) in [("hooks.json", true), ("mcp_config.json", false)] {
            let mut claude = row("claude");
            claude.rewrite_home_paths.as_mut().unwrap().files = vec![file.into()];
            let seeds = SeedRows {
                rows: vec![claude.clone(), antigravity.clone()],
                ..SeedRows::default()
            };
            let admitted =
                seeds.admit_resource(&claude, Path::new("hooks.json"), SeedKind::Resource);
            assert_eq!(admitted.is_err(), refused, "{admitted:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_rewrite_spelled_another_way_is_refused() {
        for (directory, file) in [
            ("plugins", "plugins/Known.json"),
            ("Plugins", "plugins/known.json"),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            let lists = |directory: &str, file: &str| {
                format!(
                    "copy_dirs = [\"{directory}\"]\n\
                     rewrite_home_paths = {{ files = [\"{file}\"], keys = [\"p\"] }}\n"
                )
            };
            take_over("claude", ".claude", &lists(directory, file));
            let known = "plugins/known.json";
            take_over(
                "antigravity",
                ".gemini/antigravity-cli",
                &lists("plugins", known),
            );
            let (_, config) = share(&home, "antigravity", &[(known, "{}")]);
            let error = launch(&home, "antigravity", &config).expect_err(file);
            assert!(error.is::<SeedConflict>(), "{error:#}");
        }
    }

    /// The conflict is two imports deep and only in the host's new files.
    #[test]
    #[serial_test::serial]
    fn a_discovered_conflict_leaves_a_certified_store_untouched() {
        let temporary = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = dirs::home_dir().unwrap();
        let lists = "copy_files = [\"settings.json\", \"CLAUDE.md\"]\n\
             follow_imports_in = [\"CLAUDE.md\"]\n";
        take_over("claude", ".claude", &format!("{lists}{NO_REWRITE}"));
        let files = [("settings.json", "v1"), ("CLAUDE.md", "v1")];
        let (host, config) = share(&home, "antigravity", &files);
        let store = launch(&home, "claude", &config).unwrap();
        std::fs::write(store.join("settings.json"), "local").unwrap();
        for (name, content) in [
            ("settings.json", "v2"),
            ("CLAUDE.md", "@notes.md"),
            ("notes.md", "@antigravity-oauth-token"),
            ("antigravity-oauth-token", "secret"),
        ] {
            std::fs::write(host.join(name), content).unwrap();
        }
        let id = store.file_name().unwrap().to_str().unwrap();
        let selection = ContainerAgentSelection::new("claude", None);
        let error = check_sandbox_seeds(selection, &config.session, id, &home).unwrap_err();
        assert!(error.is::<SeedConflict>(), "{error:#}");
        let fold = CredentialFold::SeedOnly;
        refresh_agent_configs_for_instance(&config, id, "claude", None, fold, false);
        let read = |name: &str| std::fs::read_to_string(store.join(name)).unwrap();
        assert_eq!([read("settings.json"), read("CLAUDE.md")], ["local", "v1"]);
        assert!(!store.join("notes.md").exists());
    }

    /// Neither role lists the file: only their configuration names it.
    #[test]
    #[serial_test::serial]
    fn a_file_two_roles_name_is_refused_when_one_rewrites_it() {
        let rewrite = "rewrite_home_paths = { files = [\"notes.json\"], keys = [\"p\"] }\n";
        // (role its store is certified for, role added, Claude's rewrite, refused)
        for (certified, added, rewrites, refused) in [
            (Some("qwen"), "claude", rewrite, true),
            (Some("claude"), "qwen", rewrite, true),
            (None, "claude", rewrite, true),
            (Some("qwen"), "claude", NO_REWRITE, false),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            let lists = "copy_files = [\"CLAUDE.md\"]\nfollow_imports_in = [\"CLAUDE.md\"]\n";
            take_over("claude", ".claude", &format!("{lists}{rewrites}"));
            let notes = format!(r#"{{"p":"{}/x"}}"#, home.display());
            let files = [
                ("CLAUDE.md", "@notes.json"),
                ("settings.json", r#"{"context":{"fileName":"notes.json"}}"#),
                ("notes.json", notes.as_str()),
            ];
            let (_, both) = share(&home, "qwen", &files);
            let id = "00000000000000aa";
            let roots = sandbox_content_roots(added, None, &both.session, &home, id).unwrap();
            let read = || std::fs::read_to_string(roots[0].path.join("notes.json")).ok();
            if let Some(certified) = certified {
                let mut alone = both.clone();
                alone.session.agent_config_dir.remove(added);
                launch(&home, certified, &alone).unwrap();
                assert_eq!(read().unwrap() == notes, certified == "qwen");
            }
            let before = read();
            let launched = launch(&home, added, &both);
            assert_eq!(launched.is_err(), refused, "{added}: {launched:?}");
            assert_eq!(read(), before);
            let app = crate::session::get_app_dir().unwrap();
            assert_eq!(roots_ready(&app, id, added, &roots).unwrap(), !refused);
            if let Err(error) = launched {
                let found = error.downcast_ref::<SeedConflict>().unwrap();
                assert_eq!(found.path, "notes.json", "{found}");
            }
        }
    }

    /// A directory is seeded only while absent, so a file another role put
    /// inside it would leave the rest of it out.
    #[test]
    #[serial_test::serial]
    fn a_directory_one_role_names_over_a_file_another_names_is_refused() {
        const BOTH: &str = r#"{"extensions":["~/.pi/agent/ext","~/.omp/agent/ext/a.json"]}"#;
        // An import takes files only, so omp publishes nothing at the directory.
        const IMPORT: &str = r#"{"extensions":["~/.pi/agent/ext/a.json"]}"#;
        for (certified, added, settings, instructions, refused) in [
            ("omp", "pi", BOTH, "", true),
            ("pi", "omp", BOTH, "", true),
            ("omp", "pi", IMPORT, "@ext", false),
            ("pi", "omp", IMPORT, "@ext", false),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            let files = [
                ("agent/settings.json", settings),
                ("agent/AGENTS.md", instructions),
                ("agent/ext/a.json", "{}"),
                ("agent/ext/b.json", "{}"),
            ];
            let (host, mut both) = share(&home, "omp", &files);
            both.session.agent_config_dir.remove("claude");
            let mut alone = both.clone();
            let dir = host.to_str().unwrap().to_owned();
            both.session.agent_config_dir.insert("pi".into(), dir);
            if certified == "pi" {
                alone = both.clone();
                alone.session.agent_config_dir.remove("omp");
            }
            let store = launch(&home, certified, &alone).unwrap();
            let seeded =
                || ["a.json", "b.json"].map(|name| store.join("agent/ext").join(name).exists());
            let first = [refused || certified == "pi", refused && certified == "pi"];
            assert_eq!(seeded(), first);
            let launched = launch(&home, added, &both);
            assert_eq!(launched.is_err(), refused, "{added}: {launched:?}");
            if let Err(error) = launched {
                let found = error.downcast_ref::<SeedConflict>().unwrap();
                assert_eq!(found.path, "agent/ext/a.json", "{found}");
                assert_eq!(seeded(), first);
            } else {
                assert_eq!(seeded(), [true, false]);
            }
        }
    }

    /// A file only a configuration names is copied once, so a role refreshing
    /// it would overwrite the copy the other keeps.
    #[test]
    #[serial_test::serial]
    fn a_file_one_role_names_is_shared_only_with_a_role_that_preserves_it() {
        for (lists, refused) in [
            ("copy_files = [\"notes.md\"]\n", true),
            (
                "copy_files = [\"notes.md\"]\npreserve_files = [\"notes.md\"]\n",
                false,
            ),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            take_over("claude", ".claude", &format!("{lists}{NO_REWRITE}"));
            let files = [
                ("settings.json", r#"{"context":{"fileName":"notes.md"}}"#),
                ("notes.md", "v1"),
            ];
            let (host, both) = share(&home, "qwen", &files);
            let mut alone = both.clone();
            alone.session.agent_config_dir.remove("claude");
            let store = launch(&home, "qwen", &alone).unwrap();
            std::fs::write(store.join("notes.md"), "local").unwrap();
            std::fs::write(host.join("notes.md"), "v2").unwrap();

            let launched = launch(&home, "claude", &both);
            assert_eq!(launched.is_err(), refused, "{launched:?}");
            let id = store.file_name().unwrap().to_str().unwrap();
            let roots = sandbox_content_roots("claude", None, &both.session, &home, id).unwrap();
            let app = crate::session::get_app_dir().unwrap();
            assert_eq!(roots_ready(&app, id, "claude", &roots).unwrap(), !refused);
            if let Err(error) = launched {
                let found = error.downcast_ref::<SeedConflict>().unwrap();
                assert_eq!(found.path, "notes.md", "{found}");
            }
            let fold = CredentialFold::SeedOnly;
            refresh_agent_configs_for_instance(&both, id, "claude", None, fold, false);
            let kept = std::fs::read_to_string(store.join("notes.md")).unwrap();
            assert_eq!(kept, "local");
        }
    }

    #[test]
    #[serial_test::serial]
    fn bundled_roles_that_copy_a_path_under_other_policies_do_not_share_it() {
        let config = ("config.toml", "");
        let context = r#"{"context":{"fileName":"QWEN.md"}}"#;
        let hooks = r#"{"extensions":["~/.pi/agent/hooks"]}"#;
        let hooks = [("agent/settings.json", hooks), ("agent/hooks/a", "")];
        // (first, second, files, path, a link in it leads out, refused)
        for (first, second, files, path, linked, refused) in [
            (
                "codex",
                "vibe",
                [config, config],
                "config.toml",
                false,
                true,
            ),
            (
                "codex",
                "kimi",
                [config, config],
                "config.toml",
                false,
                true,
            ),
            (
                "claude",
                "codex",
                [("CLAUDE.md", "@AGENTS.md"), ("AGENTS.md", "")],
                "AGENTS.md",
                false,
                true,
            ),
            (
                "gemini",
                "qwen",
                [("settings.json", context), ("QWEN.md", "")],
                "QWEN.md",
                false,
                true,
            ),
            ("pi", "omp", hooks, "agent/hooks", true, true),
            ("pi", "omp", hooks, "agent/hooks", false, false),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            let (host, mut config) = share(&home, first, &files);
            if linked {
                std::fs::write(home.join("outside"), "").unwrap();
                std::os::unix::fs::symlink(home.join("outside"), host.join(path).join("b"))
                    .unwrap();
            }
            config.session.agent_config_dir.clear();
            launch(&home, first, &config).unwrap();
            for tool in [first, second] {
                let dir = host.to_str().unwrap().to_owned();
                config.session.agent_config_dir.insert(tool.into(), dir);
            }
            let launched = launch(&home, second, &config);
            assert_eq!(launched.is_err(), refused, "{path}: {launched:?}");
            if let Err(error) = launched {
                let found = error.downcast_ref::<SeedConflict>().unwrap();
                assert_eq!(found.path, path, "{found}");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_role_that_left_claims_only_what_the_store_holds() {
        const IMPORT: &str = "@AGENTS.md";
        const CONTEXT: &str = r#"{"context":{"fileName":"AGENTS.md"}}"#;
        let rewrite = "rewrite_home_paths = { files = [\"AGENTS.md\"], keys = [\"p\"] }\n";
        // (role that leaves, role added, host file present from the start, refused)
        for (left, added, present, refused) in [
            ("claude", "codex", false, false),
            ("claude", "codex", true, true),
            ("codex", "claude", false, false),
            ("claude", "qwen", false, false),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            let lists = "copy_files = [\"CLAUDE.md\"]\nfollow_imports_in = [\"CLAUDE.md\"]\n";
            take_over("claude", ".claude", &format!("{lists}{rewrite}"));
            let files = [("CLAUDE.md", IMPORT), ("settings.json", CONTEXT)];
            let (host, mut config) = share(&home, left, &files);
            let dir = host.to_str().unwrap().to_owned();
            config.session.agent_config_dir.clear();
            config
                .session
                .agent_config_dir
                .insert(left.into(), dir.clone());
            let agents = host.join("AGENTS.md");
            if present {
                std::fs::write(&agents, "v1").unwrap();
            }
            let store = launch(&home, left, &config).unwrap();
            std::fs::write(&agents, "v1").unwrap();
            config.session.agent_config_dir.clear();
            config.session.agent_config_dir.insert(added.into(), dir);
            let launched = launch(&home, added, &config);
            assert_eq!(launched.is_err(), refused, "{left} {added}: {launched:?}");
            assert!(store.join("AGENTS.md").exists());
        }
    }

    /// The document that named the file changed after omp copied it.
    #[test]
    #[serial_test::serial]
    fn a_directory_the_store_holds_in_part_is_not_certified_for_an_added_role() {
        let temporary = tempfile::tempdir().unwrap();
        let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = dirs::home_dir().unwrap();
        let named = |path: &str| format!(r#"{{"extensions":["{path}"]}}"#);
        let settings = named("~/.omp/agent/ext/a.json");
        let files = [
            ("agent/settings.json", settings.as_str()),
            ("agent/ext/a.json", "{}"),
            ("agent/ext/b.json", "{}"),
        ];
        let (host, mut config) = share(&home, "omp", &files);
        config.session.agent_config_dir.remove("claude");
        launch(&home, "omp", &config).unwrap();
        std::fs::write(host.join("agent/settings.json"), named("~/.pi/agent/ext")).unwrap();
        let dir = host.to_str().unwrap().to_owned();
        config.session.agent_config_dir.insert("pi".into(), dir);
        let error = launch(&home, "pi", &config).unwrap_err();
        let found = error.downcast_ref::<SeedConflict>().unwrap();
        assert_eq!(found.path, "agent/ext", "{found}");
    }

    /// The store keeps what an earlier role copied, though nothing configured
    /// now accounts for it.
    #[test]
    #[serial_test::serial]
    fn a_role_added_to_a_store_is_checked_against_what_the_store_kept() {
        let rewrite = "rewrite_home_paths = { files = [\"notes.json\"], keys = [\"p\"] }\n";
        for (rewrites, refused) in [(rewrite, true), (NO_REWRITE, false)] {
            let temporary = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            let lists = "copy_files = [\"CLAUDE.md\"]\nfollow_imports_in = [\"CLAUDE.md\"]\n";
            take_over("claude", ".claude", &format!("{lists}{rewrites}"));
            let notes = format!(r#"{{"p":"{}/x"}}"#, home.display());
            let files = [
                ("CLAUDE.md", "@notes.json"),
                ("settings.json", r#"{"context":{"fileName":"notes.json"}}"#),
                ("notes.json", notes.as_str()),
            ];
            let (_, both) = share(&home, "qwen", &files);
            let mut before = both.clone();
            before.session.agent_config_dir.remove("claude");
            let store = launch(&home, "qwen", &before).unwrap();
            let mut after = both;
            after.session.agent_config_dir.remove("qwen");
            let launched = launch(&home, "claude", &after);
            assert_eq!(launched.is_err(), refused, "{launched:?}");
            if let Err(error) = launched {
                let found = error.downcast_ref::<SeedConflict>().unwrap();
                assert_eq!(found.path, "notes.json", "{found}");
            }
            let kept = std::fs::read_to_string(store.join("notes.json")).unwrap();
            assert_eq!(kept, notes);
        }
    }

    /// Its document no longer names the file, so only the certificate tells.
    #[test]
    #[serial_test::serial]
    fn a_rewrite_a_departed_role_wrote_is_refused_and_one_it_declared_is_not() {
        const LISTS: &str = "copy_files = [\"CLAUDE.md\"]\nfollow_imports_in = [\"CLAUDE.md\"]\n\
             rewrite_home_paths = { files = [\"notes.json\"], keys = [\"p\"] }\n";
        for (copied_by, refused) in [
            ("first fill", true),
            ("extension", true),
            ("refresh", true),
            ("first fill, not recorded", false),
            ("first fill, unchanged", false),
            ("plain copy since", false),
            ("container", false),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            take_over("claude", ".claude", LISTS);
            let notes = match copied_by {
                "first fill, unchanged" => "{}".to_owned(),
                _ => format!(r#"{{"p":"{}/x"}}"#, home.display()),
            };
            let named = !["refresh", "container"].contains(&copied_by);
            let files = [
                ("CLAUDE.md", if named { "@notes.json" } else { "" }),
                ("settings.json", r#"{"context":{"fileName":"notes.json"}}"#),
                ("notes.json", notes.as_str()),
            ];
            let (host, both) = share(&home, "qwen", &files);
            let alone = |tool: &str| {
                let mut config = both.clone();
                let dir = host.to_str().unwrap().to_owned();
                config.session.agent_config_dir = [(tool.to_owned(), dir)].into();
                config
            };
            if copied_by == "extension" {
                launch(&home, "codex", &alone("codex")).unwrap();
            }
            let store = launch(&home, "claude", &alone("claude")).unwrap();
            let refresh = |document: &str| {
                std::fs::write(host.join("CLAUDE.md"), document).unwrap();
                let (id, fold) = ("00000000000000aa", CredentialFold::SeedOnly);
                refresh_agent_configs_for_instance(
                    &alone("claude"),
                    id,
                    "claude",
                    None,
                    fold,
                    false,
                );
            };
            if copied_by == "refresh" {
                refresh("@notes.json");
            }
            refresh("");
            if copied_by == "container" {
                std::fs::write(store.join("notes.json"), "{}").unwrap();
            }
            assert!(store.join("notes.json").exists(), "{copied_by}");
            let receipts = crate::session::get_app_dir()
                .unwrap()
                .join("sandbox-content-receipts");
            let entries = std::fs::read_dir(receipts)
                .unwrap()
                .map(|e| e.unwrap().path());
            let certificate = entries.into_iter().find(|path| path.is_file()).unwrap();
            if copied_by.ends_with("not recorded") {
                let bytes = std::fs::read(&certificate).unwrap();
                let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                value.as_object_mut().unwrap().remove("seeded").unwrap();
                std::fs::write(&certificate, value.to_string()).unwrap();
            }
            let mut added = "qwen";
            if copied_by == "plain copy since" {
                std::fs::remove_file(store.join("notes.json")).unwrap();
                launch(&home, added, &alone(added)).unwrap();
                added = "gemini";
            }
            let before = std::fs::read(&certificate).unwrap();
            let launched = launch(&home, added, &alone(added));
            assert_eq!(launched.is_err(), refused, "{copied_by}: {launched:?}");
            if let Err(error) = launched {
                let found = error.downcast_ref::<SeedConflict>().unwrap();
                assert_eq!(found.path, "notes.json", "{found}");
                assert_eq!(std::fs::read(&certificate).unwrap(), before);
            }
        }
    }

    #[test]
    fn a_plain_copy_of_a_directory_replaces_the_rewrites_recorded_in_it() {
        let rewritten = SeededFile {
            role: ".claude".into(),
            keys: BTreeSet::from(["p".into()]),
        };
        let files = ["plugins/a.json", "plugins.json"].map(PathBuf::from);
        let mut seeded: SeededFiles = files.clone().map(|file| (file, rewritten.clone())).into();
        apply_copies(&mut seeded, &vec![("plugins".into(), None)]);
        assert_eq!(seeded.into_keys().collect::<Vec<_>>(), files[1..]);
    }

    #[test]
    #[serial_test::serial]
    fn a_refresh_does_not_scan_the_history_for_an_import_the_store_holds() {
        use super::super::seed::HISTORY_SCANS;
        let temporary = tempfile::tempdir().unwrap();
        let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = dirs::home_dir().unwrap();
        let files = [("CLAUDE.md", "@RTK.md"), ("RTK.md", "")];
        let (host, mut config) = share(&home, "qwen", &files);
        config.session.agent_config_dir.remove("qwen");
        let store = launch(&home, "claude", &config).unwrap();
        assert!(store.join("RTK.md").exists());
        let scans = |content: &str| {
            std::fs::write(host.join("CLAUDE.md"), content).unwrap();
            HISTORY_SCANS.set(0);
            let id = store.file_name().unwrap().to_str().unwrap();
            let fold = CredentialFold::SeedOnly;
            refresh_agent_configs_for_instance(&config, id, "claude", None, fold, false);
            HISTORY_SCANS.get()
        };
        let without = scans("");
        assert!(without > 0);
        assert_eq!(scans("@RTK.md"), without);
    }

    #[test]
    #[serial_test::serial]
    fn an_import_the_host_cannot_supply_leaves_the_store_alone() {
        let temporary = tempfile::tempdir().unwrap();
        let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = dirs::home_dir().unwrap();
        let (host, mut config) = share(&home, "qwen", &[("skills/a/SKILL.md", "")]);
        config.session.agent_config_dir.remove("qwen");
        let store = launch(&home, "claude", &config).unwrap();
        // What a container left where the import's directory would go.
        std::fs::write(store.join("skills/file"), "").unwrap();
        std::fs::create_dir(home.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere"), store.join("skills/link")).unwrap();
        for (parent, supplied) in [
            ("team", false),
            ("file", false),
            ("link", false),
            ("late", true),
        ] {
            let import = format!("skills/{parent}/a.md");
            if supplied {
                std::fs::create_dir(host.join("skills").join(parent)).unwrap();
                std::fs::write(host.join(&import), "").unwrap();
            }
            // Listed first, so only a completed walk seeds the marker.
            let marker = format!("{parent}.md");
            std::fs::write(host.join(&marker), "").unwrap();
            let document = format!("@{import} @{marker}");
            std::fs::write(host.join("CLAUDE.md"), document).unwrap();
            let id = store.file_name().unwrap().to_str().unwrap();
            let fold = CredentialFold::SeedOnly;
            refresh_agent_configs_for_instance(&config, id, "claude", None, fold, false);
            assert!(!store.join("skills/team").exists(), "{parent}");
            assert!(store.join(&marker).exists(), "{parent}: the refresh failed");
            assert_eq!(store.join(&import).exists(), supplied, "{parent}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_import_only_the_stored_document_names_refuses_nothing() {
        // Claude, which follows it, is certified already or added by the launch.
        for (certified, added) in [("claude", "antigravity"), ("antigravity", "claude")] {
            let temporary = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            let lists = "copy_files = [\"CLAUDE.md\"]\nfollow_imports_in = [\"CLAUDE.md\"]\n";
            take_over("claude", ".claude", &format!("{lists}{NO_REWRITE}"));
            let files = [
                ("CLAUDE.md", "clean"),
                ("antigravity-oauth-token", "secret"),
            ];
            let (_, both) = share(&home, "antigravity", &files);
            let mut alone = both.clone();
            alone.session.agent_config_dir.remove(added);
            let store = launch(&home, certified, &alone).unwrap();
            std::fs::write(store.join("CLAUDE.md"), "@antigravity-oauth-token").unwrap();
            launch(&home, added, &both).unwrap_or_else(|error| panic!("{added}: {error:#}"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_host_document_seeding_never_copies_refuses_nothing() {
        let temporary = tempfile::tempdir().unwrap();
        let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = dirs::home_dir().unwrap();
        let settings = r#"{"extensions":["~/.omp/agent/ext"]}"#;
        let files = [
            ("agent/settings.json", settings),
            ("agent/ext/a.json", "{}"),
        ];
        let (host, config) = share(&home, "omp", &files);
        let row = |tool: &str| {
            let mut rows = agent_config_mounts().iter();
            rows.find(|row| row.tool_name == tool).unwrap().clone()
        };
        for copied in [true, false] {
            let (mut omp, mut claude) = (row("omp"), row("claude"));
            omp.copy_files.retain(|_| copied);
            claude.copy_files = vec!["agent/ext/a.json".into()];
            let rows = vec![omp, claude];
            let seeds = SeedRows {
                host: host.clone(),
                rows,
                ..SeedRows::default()
            };
            let store = home.join("absent");
            let checked =
                check_configured_resources(&seeds, &host, &store, &home, &config.session, &home);
            assert_eq!(checked.is_err(), copied, "{checked:?}");
        }
    }

    /// The check reads the document the refresh leaves, parsed or skipped.
    #[test]
    #[serial_test::serial]
    fn the_document_a_refresh_leaves_decides_the_refusal() {
        const STALE: &[u8] = b"@antigravity-oauth-token\n";
        const CLEAN: &[u8] = b"clean";
        let mut oversized = STALE.to_vec();
        oversized.resize(4 * 1024 * 1024 + 1, b'a');
        let undecodable = [STALE, b"\xff"].concat();
        for (case, stored, host, preserved, refused) in [
            ("oversized", Some(STALE), Some(&oversized[..]), false, false),
            ("undecodable", Some(STALE), Some(&undecodable), false, false),
            ("missing", Some(STALE), None, false, true),
            ("replaced", Some(CLEAN), Some(STALE), false, true),
            ("preserved stale", Some(STALE), Some(CLEAN), true, true),
            ("preserved clean", Some(CLEAN), Some(STALE), true, false),
            ("preserved absent", None, Some(STALE), true, true),
            ("directory", None, Some(b"@notes"), false, false),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
            let home = dirs::home_dir().unwrap();
            let files = [("antigravity-oauth-token", "secret"), ("notes/a", "")];
            let (host_dir, config) = share(&home, "antigravity", &files);
            let store = home.join("store");
            std::fs::create_dir(&store).unwrap();
            for (dir, content) in [(&store, stored), (&host_dir, host)] {
                if let Some(content) = content {
                    std::fs::write(dir.join("CLAUDE.md"), content).unwrap();
                }
            }
            let row = |tool: &str| {
                let mut rows = agent_config_mounts().iter();
                rows.find(|row| row.tool_name == tool).unwrap().clone()
            };
            let (mut claude, mut other) = (row("claude"), row("antigravity"));
            claude.follow_imports_in = vec!["CLAUDE.md".into()];
            if preserved {
                claude.preserve_files.push("CLAUDE.md".into());
            }
            other.copy_files.push("notes".into());
            let seeds = SeedRows {
                host: host_dir.clone(),
                rows: vec![claude, other],
                ..SeedRows::default()
            };
            let session = &config.session;
            let checked =
                check_configured_resources(&seeds, &host_dir, &store, &home, session, &home);
            assert_eq!(checked.is_err(), refused, "{case}: {checked:?}");
        }
    }
}
