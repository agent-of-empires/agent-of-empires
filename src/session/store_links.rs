//! Follows the symlinks on the way to a sandbox store, and refuses one a sandbox can redirect.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

use super::config::container_config::{
    planned_workspace_mounts, sandbox_exposure_mounts, sandbox_exposure_mounts_after_move,
    sandbox_store_dirs,
};
use super::config::repo_config::resolve_sandbox_config_with_repo;
use super::config::SandboxConfig;
use super::{Instance, MAX_SYMLINK_HOPS};
use crate::containers::{DockerContainer, InspectedContainer, VolumeMount};
use crate::migrations::v033_isolate_sandbox_content::{
    host_source, sandbox_mounts, trashed_container_runs, MountOwner, SandboxMounts,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{} {}", .0.problem(), .0.fix())]
pub struct SandboxStoreLinked(pub LinkedStore);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedStore {
    pub link: PathBuf,
    /// Where `link` leads.
    pub target: PathBuf,
    pub folder: PathBuf,
    /// Whether `link` is itself in `folder`, not only its target.
    pub link_in_folder: bool,
    /// This is the agent's default config directory entry, not an ancestor or an indirect link.
    pub agent_config_link: bool,
    /// The session that can write to `folder`, quoted; `None` is the one being started.
    pub session: Option<String>,
    /// The container that still runs when that session is in the trash.
    pub trashed_container: Option<String>,
    /// Settings hide `folder`, but an existing container does not, or cannot be asked.
    pub unverified_container_mask: bool,
}

impl LinkedStore {
    pub fn problem(&self) -> String {
        let session = match &self.session {
            Some(name) => format!("the sandboxed Session {name}"),
            None => "this Session".to_string(),
        };
        format!(
            "{} is a symlink, and {session} can change {}, {}. Nothing was deleted.",
            self.link.display(),
            self.folder.display(),
            if self.link_in_folder {
                "the folder it is in"
            } else {
                "the folder it points into"
            }
        )
    }

    pub fn fix(&self) -> String {
        if let Some(container) = &self.trashed_container {
            return format!(
                "Make sure that the container {container} is stopped in the runtime it was \
                 created with, and that this runtime and the current one answer, then try again."
            );
        }
        if self.unverified_container_mask {
            return "Your settings hide that folder, but AoE cannot confirm that the existing container \
                    does. Make sure that its original runtime and the current one answer, then try \
                    again. If the container still exposes the folder, stop and remove it in the \
                    runtime it was created with before retrying."
                .into();
        }
        let (link, folder) = (self.link.display(), self.folder.display());
        // Replacing a link cannot help if the sandbox can still write where it lives.
        if self.agent_config_link && !self.link_in_folder {
            return format!(
                "If both the link and its target ({}) are dedicated to this agent, stop its \
                 sandboxed Sessions, back up the target, then replace only {link} with a real \
                 folder and copy the agent's files, including sandbox-v2, into it. If either is \
                 shared, leave the link alone and remove or narrow the writable mount of {folder} \
                 instead. An empty config folder would start the Sessions without their conversations.",
                self.target.display()
            );
        }
        let session = if self.session.is_some() {
            "that Session"
        } else {
            "this Session"
        };
        format!(
            "Leave {link} alone. Use a project or repository folder that does not expose {folder}, \
             or remove or narrow the extra_volumes entry that exposes it. If {session} has its \
             own writable sandbox files there, move {session} to the trash and make sure its \
             container stops before trying again."
        )
    }
}

/// Both paths are free of symlinks, except `path`'s last component.
struct Link {
    path: PathBuf,
    target: PathBuf,
}

/// Resolves `path` from `at`, which holds no symlink, and records each link it follows.
/// Components that do not exist are kept.
fn resolve(mut at: PathBuf, path: &Path, links: &mut Vec<Link>) -> Result<PathBuf> {
    for component in path.components() {
        match component {
            Component::RootDir => at = PathBuf::from("/"),
            Component::ParentDir => {
                at.pop();
            }
            Component::Normal(name) => {
                let next = at.join(name);
                match std::fs::read_link(&next) {
                    Ok(target) => {
                        anyhow::ensure!(
                            links.len() < MAX_SYMLINK_HOPS,
                            "too many symlinks on the way to {}",
                            next.display()
                        );
                        let index = links.len();
                        links.push(Link {
                            path: next,
                            target: PathBuf::new(),
                        });
                        at = resolve(at, &target, links)?;
                        links[index].target.clone_from(&at);
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::InvalidInput
                                | ErrorKind::NotFound
                                | ErrorKind::NotADirectory
                        ) =>
                    {
                        at = next;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| format!("reading {}", next.display()))
                    }
                }
            }
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    Ok(at)
}

/// The mounts a launch of a session would make, including the volumes that mask host folders.
pub(crate) fn planned_mounts(
    project_path: &str,
    workspace: Option<&super::WorkspaceInfo>,
    sandbox: &SandboxConfig,
) -> Result<Vec<VolumeMount>> {
    let checkout = workspace
        .and_then(|workspace| workspace.repos.first())
        .map_or(project_path, |repo| &repo.worktree_path);
    planned_mounts_with_config_source(project_path, workspace, sandbox, Path::new(checkout))
}

/// The projected mounts before a workspace's primary checkout exists. The attach plan already
/// knows its main repository, which is where the real linked checkout will read repo settings.
pub(crate) fn planned_mounts_with_config_source(
    project_path: &str,
    workspace: Option<&super::WorkspaceInfo>,
    sandbox: &SandboxConfig,
    config_source: &Path,
) -> Result<Vec<VolumeMount>> {
    let (mounts, workdir) = planned_workspace_mounts(project_path, workspace, &[])?;
    let sandbox = trusted_masks(sandbox, config_source);
    sandbox_exposure_mounts(mounts, &workdir, &sandbox)
}

/// `sandbox` without the masks that the repo config of `checkout` drops at launch. A sandbox can
/// write that file and a reused container keeps its mounts, so a mask added there does not count.
fn trusted_masks<'a>(sandbox: &'a SandboxConfig, checkout: &Path) -> Cow<'a, SandboxConfig> {
    if sandbox.volume_ignores.is_empty() {
        return Cow::Borrowed(sandbox);
    }
    // A launch that cannot read the repo config uses these settings, and warns there.
    let Ok(Some(launch)) = resolve_sandbox_config_with_repo(sandbox, checkout) else {
        return Cow::Borrowed(sandbox);
    };
    let mut trusted = sandbox.clone();
    trusted
        .volume_ignores
        .retain(|ignore| launch.volume_ignores.contains(ignore));
    Cow::Owned(trusted)
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Whether `path` is, or may be, `folder` or below it. Folders that exist are compared by identity
/// and the others by name. Only the filesystem knows which names beyond ASCII are the same, so any
/// two may be.
fn is_within(path: &Path, folder: &Path) -> bool {
    if path.starts_with(folder) {
        return true;
    }
    let Some((base, base_id)) = folder
        .ancestors()
        .find_map(|dir| Some((dir, identity(dir)?)))
    else {
        return false;
    };
    let missing = folder.strip_prefix(base).unwrap_or(folder);
    let may_be_same = |a: &OsStr, b: &OsStr| {
        a == b
            || !(a.is_ascii() && b.is_ascii())
            || (a.eq_ignore_ascii_case(b) && ignores_case(base))
    };
    path.ancestors()
        .filter(|dir| identity(dir) == Some(base_id))
        .filter_map(|dir| Some((dir, path.strip_prefix(dir).ok()?)))
        .any(|(dir, rest)| {
            let mut names = rest.iter().peekable();
            // A folder that exists is not one that is missing, whatever its name.
            let exists = |name: &&OsStr| identity(&dir.join(name)).is_some();
            if folder != base && names.peek().is_some_and(exists) {
                return false;
            }
            missing
                .iter()
                .all(|name| names.next().is_some_and(|other| may_be_same(name, other)))
        })
}

/// Whether `dir` finds its entries under the other case. Asked of `dir` itself, because a mount or
/// a single folder can have its own rule. Without an entry to try, the answer is yes.
fn ignores_case(dir: &Path) -> bool {
    // Not followed: a symlink that differs only in case is another file.
    let id = |path: &Path| {
        let found = std::fs::symlink_metadata(path).ok()?;
        Some((found.dev(), found.ino()))
    };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .find_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let upper = name.to_ascii_uppercase();
            let other = if upper == name {
                name.to_ascii_lowercase()
            } else {
                upper
            };
            (other != name).then(|| id(&dir.join(other)) == id(&entry.path()))
        })
        .unwrap_or(true)
}

/// A link a sandbox can write, and the mounted folder it writes it through.
struct Reached<'a> {
    link: &'a Link,
    link_in_folder: bool,
    folder: PathBuf,
}

/// The first of `links` that `mounts` leave writable, and the first that only a mount over a folder
/// keeps out of reach.
fn exposure<'a>(
    links: &'a [Link],
    mounts: &[VolumeMount],
    read_only_holds: bool,
) -> (Option<Reached<'a>>, Option<Reached<'a>>) {
    let mut covered = None;
    for mount in mounts {
        if mount.read_only && read_only_holds {
            continue;
        }
        let Some(source) = host_source(&mount.host_path) else {
            continue;
        };
        let folder = resolve(PathBuf::from("/"), &source, &mut Vec::new()).unwrap_or(source);
        // A mount over a direct child hides it, through this mapping only. The sandbox can
        // rename the folders above a deeper mount. Compared by spelling: a doubtful match
        // must not hide anything.
        let target = Path::new(&mount.container_path);
        let hidden = |path: &Path| {
            !mount.container_path.is_empty()
                && mounts.iter().any(|other| {
                    let other = Path::new(&other.container_path);
                    other != target
                        && other.strip_prefix(target).is_ok_and(|below| {
                            below.components().count() == 1 && path.starts_with(folder.join(below))
                        })
                })
        };
        let within = |path: &Path| is_within(path, &folder);
        let writable = |path: &Path| within(path) && !hidden(path);
        let holds = |link: &Link| link.path.parent().is_some_and(writable);
        if let Some(link) = links
            .iter()
            .find(|link| writable(&link.target) || holds(link))
        {
            let link_in_folder = holds(link);
            let reached = Reached {
                link,
                link_in_folder,
                folder,
            };
            return (Some(reached), covered);
        }
        if covered.is_none() {
            let in_folder = |link: &Link| link.path.parent().is_some_and(within);
            let found = links
                .iter()
                .find(|link| within(&link.target) || in_folder(link))
                .map(|link| (link, in_folder(link)));
            covered = found.map(|(link, link_in_folder)| Reached {
                link,
                link_in_folder,
                folder,
            });
        }
    }
    (None, covered)
}

/// What each existing container of a session mounts: the one it was last launched on and the one
/// under its name in the current runtime. A mount without a host source only covers.
fn existing_container_mounts(entry: &SandboxMounts) -> Result<Vec<(Vec<VolumeMount>, bool)>> {
    let cover = |container_path: String| VolumeMount {
        host_path: String::new(),
        container_path,
        read_only: false,
    };
    let trashed = entry
        .owner
        .as_ref()
        .is_some_and(|owner| owner.trashed.is_some());
    let mounts = |inspected: InspectedContainer, read_only_holds| {
        if trashed && !inspected.running {
            return None;
        }
        let mut mounts = inspected.bind_mounts;
        // Unknown volume drivers may themselves bind a host folder. Only the volumes the
        // existing inspector proves private can hide anything.
        mounts.extend(
            inspected
                .ordinary_mounts
                .into_iter()
                .map(|mount| cover(mount.container_path.to_string_lossy().into_owned())),
        );
        Some((mounts, read_only_holds))
    };
    let mut found = Vec::new();
    if let Some(pin) = &entry.pin {
        let pin = pin.as_ref().map_err(|error| anyhow::anyhow!("{error:#}"))?;
        let mut runtime = pin.runtime.clone();
        // The folder this was captured in can be gone, and then no command starts there.
        if !runtime.cwd.is_dir() {
            runtime.cwd = "/".into();
        }
        if runtime.container_exists(&pin.container_id)?
            && (!trashed || runtime.container_runs(&pin.container_id)?)
        {
            let inspected = runtime
                .inspect_container(&pin.container_id)?
                .context("the original container runtime did not describe the container")?;
            found.extend(mounts(inspected, runtime.supports_read_only_volumes()));
        }
    }
    let container = DockerContainer::from_session_id(&entry.session_id);
    if container.exists()? && (!trashed || container.is_running()?) {
        let inspected = container
            .inspect()?
            .context("the container runtime did not describe the container")?;
        found.extend(mounts(
            inspected,
            container.runtime().supports_read_only_volumes(),
        ));
    }
    Ok(found)
}

/// Refuses a symlink on the way to `paths` that is in, or leads to, a folder mounted writable in
/// a sandboxed session. `own` lists the mounts of the session being started, `own_id`: they stand
/// in for those of its stored row, which can be about to change.
pub(crate) fn ensure_safe_links(
    paths: &[PathBuf],
    own_id: Option<&str>,
    own: impl FnOnce() -> Result<Vec<VolumeMount>>,
) -> Result<()> {
    let mut links = Vec::new();
    for path in paths {
        let mut found = Vec::new();
        resolve(PathBuf::from("/"), path, &mut found)?;
        links.append(&mut found);
    }
    if links.is_empty() {
        return Ok(());
    }
    let mounts = sandbox_mounts(&super::get_app_dir()?, own_id, own()?)?;
    let read_only_holds = crate::containers::get_container_runtime().supports_read_only_volumes();
    for entry in &mounts {
        let owner = entry.owner.as_ref();
        // The container keeps the runtime it was created on; the next launch uses the current one.
        let holds = read_only_holds && owner.is_none_or(|owner| owner.read_only_holds);
        let (open, covered) = exposure(&links, &entry.mounts, holds);
        let mut unverified_container_mask = false;
        // Asked only for a covered link: a launch reuses a container with the mounts it has.
        let reached = open.or_else(|| {
            let covered = covered?;
            let reached = match existing_container_mounts(entry) {
                Ok(containers) => containers
                    .iter()
                    .find_map(|(mounts, read_only_holds)| exposure(&links, mounts, *read_only_holds).0),
                Err(error) => {
                    tracing::warn!(target: "containers.runtime", session = %entry.session_id, %error, "cannot tell what a sandbox container mounts");
                    Some(covered)
                }
            };
            unverified_container_mask = reached.is_some();
            reached
        });
        let Some(reached) = reached else {
            continue;
        };
        // Asked only here: a runtime call for each trashed session would slow every launch.
        let trashed = owner.and_then(|owner| owner.trashed.as_ref());
        if trashed.is_some_and(|row| !trashed_container_runs(row)) {
            continue;
        }
        return Err(SandboxStoreLinked(LinkedStore {
            link: reached.link.path.clone(),
            target: reached.link.target.clone(),
            link_in_folder: reached.link_in_folder,
            agent_config_link: false,
            folder: reached.folder,
            trashed_container: owner.and_then(MountOwner::trashed_container),
            unverified_container_mask,
            session: owner.map(|owner| owner.name.clone()),
        })
        .into());
    }
    Ok(())
}

/// [`ensure_safe_links`] for a store that AoE reads or writes outside a launch of its session.
pub(crate) fn ensure_safe_path(path: &Path) -> Result<()> {
    ensure_safe_links(&[path.to_path_buf()], None, || Ok(Vec::new()))
}

/// [`ensure_safe_links`] for every store a launch of `tool` fills.
pub(crate) fn ensure_safe_agent_stores(
    tool: &str,
    command: Option<&str>,
    session: &super::config::SessionConfig,
    instance_id: &str,
    own: impl FnOnce() -> Result<Vec<VolumeMount>>,
) -> Result<()> {
    let Some(agent) = super::config::container_config::resolve_active_agent(tool, command, session)
    else {
        return Ok(());
    };
    let home = dirs::home_dir().context("Could not find home directory")?;
    let declared = session.agent_config_dir_for(tool, &home);
    let stores = sandbox_store_dirs(agent.name, &home, declared.as_deref(), instance_id)?;
    ensure_safe_links(&stores, Some(instance_id), own).map_err(|error| {
        // A custom config directory may be shared. Only suggest replacing a known agent entry.
        if declared.is_some() {
            return error;
        }
        match error.downcast::<SandboxStoreLinked>() {
            Ok(mut linked) => {
                linked.0.agent_config_link = stores.iter().any(|store| {
                    store.parent().and_then(Path::parent).is_some_and(|dir| {
                        dir.parent()
                            .zip(dir.file_name())
                            .is_some_and(|(parent, leaf)| {
                                resolve(PathBuf::from("/"), parent, &mut Vec::new())
                                    .is_ok_and(|parent| parent.join(leaf) == linked.0.link)
                            })
                    })
                });
                linked.into()
            }
            Err(error) => error,
        }
    })
}

/// [`ensure_safe_agent_stores`] for `instance`; a session without a sandbox has none.
pub(crate) fn ensure_safe_instance_stores(
    instance: &Instance,
    config: &super::config::Config,
) -> Result<()> {
    if !instance.is_sandboxed() {
        return Ok(());
    }
    ensure_safe_agent_stores(
        &instance.tool,
        Some(&instance.get_tool_command()),
        &config.session,
        &instance.id,
        || {
            planned_mounts(
                &instance.project_path,
                instance.workspace_info.as_ref(),
                &config.sandbox,
            )
        },
    )
}

/// Refuses with [`SandboxStoreLinked`] when a launch of `instance`, with the settings on disk,
/// would. For a caller about to stop something it means to launch again: `instance` is the
/// session as that launch sees it.
pub fn ensure_safe_relaunch(instance: &Instance) -> Result<()> {
    ensure_safe_relaunch_from(instance, Path::new(&instance.project_path))
}

/// The relaunch check before moving a checkout: its existing source proves the future git layout.
#[doc(hidden)]
pub fn ensure_safe_relaunch_from(instance: &Instance, source: &Path) -> Result<()> {
    if !instance.is_sandboxed() {
        return Ok(());
    }
    let config = super::config::profile_config::resolve_config(&instance.effective_profile())?;
    if source == Path::new(&instance.project_path) || instance.workspace_info.is_some() {
        return ensure_safe_instance_stores(instance, &config);
    }
    ensure_safe_agent_stores(
        &instance.tool,
        Some(&instance.get_tool_command()),
        &config.session,
        &instance.id,
        || {
            let sandbox = trusted_masks(&config.sandbox, source);
            sandbox_exposure_mounts_after_move(source, Path::new(&instance.project_path), &sandbox)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ContainerRuntimeName as Runtime;

    /// The runtime setting can change after a container was created, and Apple Container mounts a
    /// read-only volume writable.
    #[test]
    #[serial_test::serial]
    fn a_store_link_into_a_read_only_mount_depends_on_the_runtime_of_the_container() {
        let app = crate::session::test_support::isolate_app_dir();
        let shared = tempfile::tempdir().unwrap();
        let entry = format!("{}:/shared:ro", shared.path().display());
        let link = app.path().join(".claude");
        let ssh = app.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();
        // An `extra_volumes` entry at the container path of `~/.ssh` replaces that mount.
        let replaced = "keys:/root/.ssh";
        for (folder, runtime, extra, refused) in [
            (shared.path(), None, entry.as_str(), false),
            (shared.path(), Some(Runtime::Docker), &entry, false),
            (shared.path(), Some(Runtime::AppleContainer), &entry, true),
            (&ssh, Some(Runtime::Docker), &entry, false),
            (&ssh, Some(Runtime::AppleContainer), &entry, true),
            (&ssh, Some(Runtime::AppleContainer), replaced, false),
        ] {
            crate::session::update_config(|config| {
                config.sandbox.extra_volumes = vec![extra.into()];
                config.sandbox.mount_ssh = true;
            })
            .unwrap();
            _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(folder.join("claude"), &link).unwrap();
            let mut row = Instance::new("other", "/nonexistent/other");
            row.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
            row.sandbox_pin = runtime.map(|kind| {
                let (mut pin, _) =
                    crate::session::test_support::fake_sandbox_pin(shared.path(), "c1", 0, "");
                pin.runtime.kind = kind;
                pin
            });
            let sessions = crate::session::get_app_dir().unwrap().join("sessions.json");
            std::fs::write(sessions, serde_json::to_vec(&[&row]).unwrap()).unwrap();
            let store = [link.join("sandbox-v2")];
            let checked = ensure_safe_links(&store, None, || Ok(Vec::new()));
            assert_eq!(
                checked.is_err(),
                refused,
                "{runtime:?} {extra}: {checked:?}"
            );
            let sandbox = crate::session::Config::load().unwrap().sandbox;
            let own = || planned_mounts(&row.project_path, None, &sandbox);
            let restarted = ensure_safe_links(&store, Some(&row.id), own);
            assert_eq!(
                restarted.is_err(),
                refused,
                "{runtime:?} {extra}: {restarted:?}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_session_is_checked_as_it_will_be_and_not_as_it_is_stored() {
        let app = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        for dir in ["old", "new"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        let mut row = Instance::new("moved", root.join("old").to_str().unwrap());
        row.tool = "claude".into();
        row.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
        let sessions = crate::session::get_app_dir().unwrap().join("sessions.json");
        std::fs::write(sessions, serde_json::to_vec(&[&row]).unwrap()).unwrap();
        std::os::unix::fs::symlink(root.join("old"), app.path().join(".claude")).unwrap();
        assert!(ensure_safe_relaunch(&row).is_err());
        row.project_path = root.join("new").to_string_lossy().into_owned();
        ensure_safe_relaunch(&row).unwrap();
        // Another session still sees the stored row.
        row.id = "another".into();
        assert!(ensure_safe_relaunch(&row).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn a_separate_worktree_move_cannot_rely_on_a_disappearing_glob_directory() {
        let home = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let (_runtime, _) = crate::session::test_support::missing_container_runtime(root.path());
        let (main, _) = crate::git::test_support::init_repo();
        let source = root.path().canonicalize().unwrap().join("old");
        let destination = source.with_file_name("new");
        let git = crate::git::GitWorktree::new(main.path().into()).unwrap();
        git.create_worktree("moving", &source, true, None).unwrap();
        std::fs::create_dir(source.join("payload")).unwrap();
        std::os::unix::fs::symlink(source.join("payload"), source.join("fixed-cache")).unwrap();
        std::os::unix::fs::symlink(
            destination.join("fixed-cache/claude"),
            home.path().join(".claude"),
        )
        .unwrap();
        crate::session::update_config(|config| {
            config.sandbox.volume_ignores = vec!["*-cache".into()];
        })
        .unwrap();
        let mut row = Instance::new("Moving", destination.to_str().unwrap());
        row.tool = "claude".into();
        row.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
        let error = ensure_safe_relaunch_from(&row, &source).unwrap_err();
        assert!(error.is::<SandboxStoreLinked>(), "{error:#}");
        assert!(source.join(".git").exists());
        assert!(!destination.exists());

        // The real post-move expansion cannot see that directory, unlike a real directory
        // or a relative link to a real sibling, both of which travel with the checkout.
        git.move_worktree(&source, &destination).unwrap();
        assert!(!destination.join("fixed-cache").is_dir());
        let error = ensure_safe_relaunch(&row).unwrap_err();
        assert!(error.is::<SandboxStoreLinked>(), "{error:#}");
    }

    /// macOS has `/tmp` and `/var` as symlinks, and some hosts have `/home` as one.
    #[test]
    #[serial_test::serial]
    fn a_home_below_a_symlink_is_safe_unless_a_sandbox_holds_the_folder_it_leads_to() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("real/user/project")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("home")).unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&root.join("home/user"));
        let session = crate::session::config::SessionConfig::default();
        for (project, refused) in [
            ("home/user/project", false),
            ("real/user/project", false),
            ("real", true),
        ] {
            let project = root.join(project);
            let own = || planned_mounts(project.to_str().unwrap(), None, &SandboxConfig::default());
            let checked = ensure_safe_agent_stores("claude", None, &session, "test-id", own);
            if refused {
                let error = checked.unwrap_err();
                let linked = error.downcast_ref::<SandboxStoreLinked>().unwrap();
                assert_eq!(linked.0.link, root.join("home"));
                let fix = linked.0.fix();
                assert!(fix.starts_with("Leave "), "{fix}");
                assert!(fix.contains("remove or narrow the extra_volumes"), "{fix}");
            } else {
                checked.unwrap();
            }
        }
    }

    /// A fake `docker` in `dir`. It answers `container inspect` with the returned file, or says
    /// that there is none, and fails every call while that file holds `down`.
    fn fake_docker(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let answer = dir.join("container");
        let program = dir.join("docker");
        let script = format!(
            "#!/bin/sh\nanswer='{}'\n\
             grep -qs '^down$' \"$answer\" && {{ echo 'daemon is not running' >&2; exit 1; }}\n\
             case \"$1 $2\" in\n\
             'volume inspect')\n\
             [ -f \"$answer-volume\" ] && exec cat \"$answer-volume\"\n\
             echo '[{{\"Driver\":\"local\",\"Options\":null}}]';;\n\
             'container inspect')\n\
             if [ \"$3\" = '-f' ] && [ -f \"$answer\" ]; then\n\
             grep -q '\"Running\":true' \"$answer\" && echo true || echo false; exit 0; fi\n\
             [ -f \"$answer\" ] && exec cat \"$answer\"\n\
             echo \"Error response from daemon: No such container: $3\" >&2; exit 1;;\n\
             *) exit 1;;\nesac\n",
            answer.display()
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        answer
    }

    #[test]
    #[serial_test::serial]
    fn a_mask_counts_only_when_the_existing_container_mounts_it() {
        let app = crate::session::test_support::isolate_app_dir();
        let bin = tempfile::tempdir().unwrap();
        let answer = fake_docker(bin.path());
        let _path = crate::session::test_support::path_prepended(bin.path());
        let project = tempfile::tempdir().unwrap();
        let project = project.path().canonicalize().unwrap();
        std::fs::create_dir_all(project.join("cache/claude")).unwrap();
        std::os::unix::fs::symlink(project.join("cache/claude"), app.path().join(".claude"))
            .unwrap();
        let store = [app.path().join(".claude/sandbox-v2")];
        let name = project.file_name().unwrap().to_str().unwrap();
        crate::session::update_config(|config| {
            config.sandbox.volume_ignores = vec!["cache".into()];
        })
        .unwrap();
        let sandbox = crate::session::Config::load().unwrap().sandbox;
        let base = format!("/workspace/{name}");
        let bind = |source: &Path, at: &str| {
            serde_json::json!(
                {"Type": "bind", "Source": source, "Destination": at, "RW": true}
            )
        };
        let volume = serde_json::json!(
            {"Type": "volume", "Name": "v", "Destination": format!("{base}/cache"), "RW": true}
        );
        let inspected = |mounts: &[&serde_json::Value]| {
            serde_json::json!([{"Id": "c1", "State": {"Running": false}, "Mounts": mounts}])
                .to_string()
        };
        let root = bind(&project, &base);
        let over_mask = bind(&project.join("cache"), &format!("{base}/cache"));
        let mut row = Instance::new("other", project.to_str().unwrap());
        row.tool = "claude".into();
        row.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
        // The container on the runtime the session was last launched on, which has no mask.
        let pinned = tempfile::tempdir().unwrap();
        let pinned_docker = fake_docker(pinned.path());
        let (mut pin, _) =
            crate::session::test_support::fake_sandbox_pin(pinned.path(), "c1", 0, "");
        pin.runtime.program = pinned.path().join("docker");
        for (container, volume_config, pin, refused) in [
            (None, None, None, false),
            (Some(inspected(&[&root, &volume])), None, None, false),
            (Some(inspected(&[&root])), None, None, true),
            (
                Some(inspected(&[&root, &volume])),
                Some("[{\"Driver\":\"unknown\"}]".to_owned()),
                None,
                true,
            ),
            (Some(inspected(&[&root, &over_mask])), None, None, true),
            (Some("down".to_owned()), None, None, true),
            (Some("{".to_owned()), None, None, true),
            (None, None, Some((pin.clone(), inspected(&[&root]))), true),
            (
                None,
                None,
                Some((pin.clone(), inspected(&[&root, &volume]))),
                false,
            ),
            (
                Some(inspected(&[&root, &volume])),
                None,
                Some((pin.clone(), inspected(&[&root]))),
                true,
            ),
        ] {
            _ = std::fs::remove_file(&answer);
            if let Some(container) = &container {
                std::fs::write(&answer, container).unwrap();
            }
            let volume_answer = answer.with_file_name("container-volume");
            _ = std::fs::remove_file(&volume_answer);
            if let Some(volume) = &volume_config {
                std::fs::write(&volume_answer, volume).unwrap();
            }
            row.sandbox_pin = pin.map(|(pin, inspected)| {
                std::fs::write(&pinned_docker, inspected).unwrap();
                pin
            });
            let sessions = crate::session::get_app_dir().unwrap().join("sessions.json");
            std::fs::write(sessions, serde_json::to_vec(&[&row]).unwrap()).unwrap();
            let own = || planned_mounts(&row.project_path, None, &sandbox);
            for checked in [
                ensure_safe_path(&store[0]),
                ensure_safe_links(&store, Some(&row.id), own),
                ensure_safe_relaunch(&row),
            ] {
                let linked = checked.as_ref().err().map(|error| {
                    let error = error.downcast_ref::<SandboxStoreLinked>().unwrap();
                    error.0.unverified_container_mask
                });
                assert_eq!(
                    linked,
                    refused.then_some(true),
                    "{container:?}: {checked:?}"
                );
            }
        }
        row.trashed_at = Some(crate::time::Timestamp::now());
        row.sandbox_pin = Some(pin);
        let sessions = crate::session::get_app_dir().unwrap().join("sessions.json");
        std::fs::write(sessions, serde_json::to_vec(&[&row]).unwrap()).unwrap();
        let running = |payload: String| payload.replace("\"Running\":false", "\"Running\":true");
        std::fs::write(&answer, running(inspected(&[&root, &volume]))).unwrap();
        std::fs::write(pinned_docker.with_file_name("container-volume"), "{").unwrap();
        for (original, refused) in [
            (inspected(&[&root, &volume]), false), // Stopped: do not ask its broken volume driver.
            (running(inspected(&[&root])), true),
            ("down".into(), true),
        ] {
            std::fs::write(&pinned_docker, original).unwrap();
            let checked = crate::migrations::v033_isolate_sandbox_content::TRASHED_CONTAINER_RUNS
                .with(|flag| {
                    let was = flag.replace(true);
                    let checked = ensure_safe_path(&store[0]);
                    flag.set(was);
                    checked
                });
            assert_eq!(checked.is_err(), refused, "{checked:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_mask_hides_a_store_link_only_through_its_own_mount() {
        use crate::session::config::VolumeIgnoresStrategy::{Anonymous, Named};
        let app = crate::session::test_support::isolate_app_dir();
        let bin = tempfile::tempdir().unwrap();
        fake_docker(bin.path());
        let _path = crate::session::test_support::path_prepended(bin.path());
        let project = tempfile::tempdir().unwrap();
        let project = project.path().canonicalize().unwrap();
        std::fs::create_dir_all(project.join("cache/claude")).unwrap();
        std::fs::create_dir(project.join(".agent-of-empires")).unwrap();
        std::os::unix::fs::symlink(project.join("cache/claude"), app.path().join(".claude"))
            .unwrap();
        let store = [app.path().join(".claude/sandbox-v2")];
        let name = project.file_name().unwrap().to_str().unwrap();
        let over_mask = format!("{}/cache:/workspace/{name}/cache", project.display());
        let alias = format!("{}:/alias", project.display());
        let mut row = Instance::new("other", project.to_str().unwrap());
        row.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
        let sessions = crate::session::get_app_dir().unwrap().join("sessions.json");
        std::fs::write(sessions, serde_json::to_vec(&[&row]).unwrap()).unwrap();
        for (mask, strategy, extra, repo_masks, refused) in [
            (Some("cache"), Anonymous, None, None, false),
            (Some("cach?"), Named, None, None, false),
            (Some("**/cache"), Anonymous, None, None, false),
            (Some("cache"), Named, Some(&over_mask), None, true),
            (Some("cache"), Anonymous, Some(&alias), None, true),
            (Some("cache/claude"), Anonymous, None, None, true),
            // The repo file can take a mask away, but not add one.
            (Some("cache"), Anonymous, None, Some("[]"), true),
            (None, Anonymous, None, Some("['cache']"), true),
        ] {
            crate::session::update_config(|config| {
                config.sandbox.volume_ignores = mask.into_iter().map(String::from).collect();
                config.sandbox.volume_ignores_strategy = strategy;
                config.sandbox.extra_volumes = extra.into_iter().cloned().collect();
            })
            .unwrap();
            let repo = repo_masks.map_or(String::new(), |masks| {
                format!("[sandbox]\nvolume_ignores = {masks}\n")
            });
            std::fs::write(project.join(".agent-of-empires/config.toml"), repo).unwrap();
            let sandbox = crate::session::Config::load().unwrap().sandbox;
            let own = || planned_mounts(&row.project_path, None, &sandbox);
            for checked in [
                ensure_safe_links(&store, None, || Ok(Vec::new())),
                ensure_safe_links(&store, Some(&row.id), own),
            ] {
                assert_eq!(
                    checked.is_err(),
                    refused,
                    "{mask:?} {extra:?} {repo_masks:?}: {checked:?}"
                );
            }
        }
    }

    #[test]
    fn a_missing_folder_has_each_spelling_its_filesystem_accepts() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("probe")).unwrap();
        let ignores_case = root.path().join("PROBE").exists();
        let folder = root.path().join("probe/store");
        assert!(is_within(&root.path().join("probe/store/claude"), &folder));
        let other = root.path().join("probe/STORE/claude");
        assert!(is_within(&other, &folder), "an empty folder does not tell");
        std::fs::write(root.path().join("probe/entry"), "").unwrap();
        _ = std::os::unix::fs::symlink("entry", root.path().join("probe/ENTRY"));
        assert_eq!(is_within(&other, &folder), ignores_case);
        assert!(!is_within(&root.path().join("probe/stores"), &folder));
        // Names beyond ASCII may be the same, unless one folder exists.
        let accented = root.path().join("probe/\u{3a3}/claude");
        assert!(is_within(&accented, &root.path().join("probe/\u{3c2}")));
        std::fs::create_dir_all(&accented).unwrap();
        assert!(!is_within(&accented, &folder));
    }
}
