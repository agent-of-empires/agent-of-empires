//! Shared worktree cleanup utilities used by both CLI and TUI deletion paths.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::containers::DockerContainer;
use crate::session::path_identity::{canonicalize_or_raw, CleanupProtection};
use crate::session::Instance;

use super::open_repo_at;
use super::GitWorktree;

#[derive(Clone, Copy)]
pub(crate) struct WorktreeCleanupOptions {
    pub force: bool,
    pub allow_container_removal: bool,
    pub allow_root_cleanup: bool,
    /// Many large checkouts deleted in a row can stall a Mac.
    pub in_background: bool,
}

/// Cap on the number of dirty file entries we list inline in error messages so
/// the TUI output pane does not get blown out on a worktree with thousands of
/// changes (e.g., `target/` accidentally tracked).
const MAX_DIRTY_FILES_LISTED: usize = 30;

/// Cap on how many empty parent directories `prune_empty_parent_dirs` will
/// climb after a worktree removal. Shallow templates need 0-1 hops; deeper
/// nested templates like `../{repo-name}-worktrees/{branch}/{repo-name}` need
/// 2. Higher than that suggests a pathological template and we'd rather stop
/// than walk too far up the user's filesystem.
const MAX_PARENT_PRUNE_HOPS: usize = 4;

/// Walk up from a removed worktree path, deleting empty wrapper directories
/// that `git worktree add` created as a side effect of a nested path template.
///
/// Empty-only by design: uses `remove_dir`, never `remove_dir_all`. Anything
/// non-empty (e.g., a sibling repo cloned by an `on_create` hook) keeps the
/// wrapper alive so the user can decide what to do with the orphan.
///
/// Stops on:
/// - First non-empty / inaccessible parent
/// - Any directory that is `main_repo` itself or an ancestor of it
/// - The user's home directory or any of its ancestors
/// - Filesystem root
/// - `MAX_PARENT_PRUNE_HOPS` levels climbed
///
/// Best-effort: failures are logged and swallowed. The caller's worktree
/// removal already succeeded; an orphaned wrapper is a cosmetic leak, not a
/// reason to fail the deletion.
fn prune_empty_parent_dirs(
    worktree_path: &Path,
    main_repo: &Path,
    protection: &[&CleanupProtection],
) {
    let main_canonical = canonicalize_or_raw(main_repo);
    let home = dirs::home_dir();

    let mut current = worktree_path.parent().map(|p| p.to_path_buf());
    let mut hops = 0;

    while let Some(parent) = current {
        if hops >= MAX_PARENT_PRUNE_HOPS {
            break;
        }

        // Filesystem root has no parent; never try to remove it.
        if parent.parent().is_none() {
            break;
        }

        let parent_canonical = canonicalize_or_raw(&parent);
        if protection
            .iter()
            .any(|owner| owner.references_path(&parent))
        {
            break;
        }

        // Refuse to touch the main repo or any of its ancestors.
        if main_canonical.starts_with(&parent_canonical) {
            break;
        }

        // Refuse to touch the user's home dir or any of its ancestors.
        if let Some(h) = &home {
            if h.starts_with(&parent_canonical) {
                break;
            }
        }

        match std::fs::remove_dir(&parent) {
            Ok(()) => {
                tracing::debug!(target: "git.worktree",
                    path = %parent.display(),
                    "removed empty worktree wrapper dir"
                );
                current = parent.parent().map(|p| p.to_path_buf());
                hops += 1;
            }
            Err(e) => {
                tracing::debug!(target: "git.worktree",
                    path = %parent.display(),
                    error = %e,
                    "stopped pruning at non-empty or inaccessible parent"
                );
                break;
            }
        }
    }
}

/// Remove a worktree directory from the filesystem.
///
/// Always tries `remove_dir` first (fast path for empty dirs). When `force`
/// is true, falls back to `remove_dir_all` for non-empty directories.
/// Refuses to delete the directory if it is the main repo itself.
///
/// On failure, retries a few times with short delays to handle macOS
/// Docker Desktop VirtioFS propagation delays after container removal.
pub fn remove_worktree_dir(
    worktree_path: &Path,
    main_repo: &Path,
    force: bool,
) -> std::io::Result<()> {
    let wt = worktree_path
        .canonicalize()
        .unwrap_or(worktree_path.to_path_buf());
    let mr = main_repo.canonicalize().unwrap_or(main_repo.to_path_buf());
    if wt == mr {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "worktree path is the same as the main repo -- refusing to delete",
        ));
    }

    for attempt in 0..5 {
        if !worktree_path.exists() {
            return Ok(());
        }
        let result = std::fs::remove_dir(worktree_path);
        if result.is_ok() {
            return Ok(());
        }
        if force {
            let result = std::fs::remove_dir_all(worktree_path);
            if result.is_ok() {
                return Ok(());
            }
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }

    // Final attempt -- return the error
    if !worktree_path.exists() {
        return Ok(());
    }
    let result = std::fs::remove_dir(worktree_path);
    if result.is_ok() || !force {
        return result;
    }
    std::fs::remove_dir_all(worktree_path)
}

/// Returns true if a `git worktree remove` stderr indicates the failure was
/// caused by modified or untracked files (i.e., re-running with `--force` would
/// resolve it). Matches the wording git itself uses: "contains modified or
/// untracked files, use --force to delete it".
pub fn is_dirty_worktree_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("modified or untracked files")
        || (lower.contains("--force") && lower.contains("contains"))
}

/// Returns true if a `git worktree` stderr indicates git has no admin entry
/// for the path (`fatal: '<path>' is not a working tree`).
///
/// This is the "already gone from git's point of view" case, not a failure to
/// act on: the checkout can still be on disk with a dangling `.git` pointer
/// (its `gitdir:` target under `.git/worktrees/` was pruned or the repo was
/// re-cloned), so `git worktree remove` refuses while the directory itself is
/// still ours to delete. Callers recover by removing the directory by hand and
/// pruning, the same path a missing `.git` takes.
///
/// Without this classifier the error fell through to the generic arm and the
/// trash auto-purge failed on every hourly sweep forever, never draining the
/// expired session (#3171).
pub fn is_not_a_worktree_error(error: &str) -> bool {
    error.to_lowercase().contains("is not a working tree")
}

/// Enumerate modified, staged, and untracked files inside a worktree using
/// libgit2. Returns a vec of `"<status> <path>"` entries (e.g.
/// `"modified src/foo.rs"`, `"untracked debug.log"`).
///
/// Returns an empty vec if the path is not a git repo or the status walk fails;
/// the caller treats this as "no list available" and falls back to the bare
/// stderr.
pub fn list_dirty_files(worktree_path: &Path) -> Vec<String> {
    dirty_files(worktree_path).unwrap_or_default()
}

/// Whether `worktree_path` has modified, staged or untracked files. A checkout that cannot be read
/// counts as changed.
pub fn may_have_uncommitted_changes(worktree_path: &Path) -> bool {
    dirty_files(worktree_path).map_or(true, |files| !files.is_empty())
}

fn dirty_files(worktree_path: &Path) -> Result<Vec<String>, git2::Error> {
    let repo = open_repo_at(worktree_path)?;

    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false)
        // A check must not take `index.lock` from an agent's git.
        .update_index(false);

    let statuses = repo.statuses(Some(&mut opts))?;

    let mut out = Vec::new();
    for entry in statuses.iter() {
        let path = entry.path().unwrap_or("<unreadable path>").to_string();
        let label = describe_status(entry.status());
        out.push(format!("{} {}", label, path));
    }
    Ok(out)
}

fn describe_status(status: git2::Status) -> &'static str {
    if status.contains(git2::Status::CONFLICTED) {
        "conflicted"
    } else if status.intersects(git2::Status::WT_NEW) {
        "untracked"
    } else if status.intersects(git2::Status::INDEX_NEW) {
        "added   "
    } else if status.intersects(git2::Status::WT_DELETED | git2::Status::INDEX_DELETED) {
        "deleted "
    } else if status.intersects(git2::Status::WT_RENAMED | git2::Status::INDEX_RENAMED) {
        "renamed "
    } else if status.intersects(git2::Status::WT_TYPECHANGE | git2::Status::INDEX_TYPECHANGE) {
        "typechg "
    } else if status.intersects(git2::Status::WT_MODIFIED | git2::Status::INDEX_MODIFIED) {
        "modified"
    } else {
        "changed "
    }
}

/// Build a "worktree is dirty" error message for the host-side dirty check
/// in `perform_deletion`. Returns `None` if the worktree has no uncommitted
/// changes. The message is formatted the same way as
/// `enrich_worktree_remove_error`: a short lead line followed by a capped
/// list of dirty paths.
///
/// Used to gate the destructive in-container preclean for sandboxed
/// sessions: the preclean's `find . -delete` wipes the worktree
/// unconditionally, which silently violates the `force_delete=false`
/// contract for users with untracked files. The caller checks this
/// before running preclean, surfaces the message as a deletion error,
/// and skips both preclean and host-side worktree removal for that
/// path.
pub fn dirty_worktree_message(worktree_path: &Path) -> Option<String> {
    let dirty = list_dirty_files(worktree_path);
    if dirty.is_empty() {
        return None;
    }
    let total = dirty.len();
    let mut out = String::with_capacity(96 + total * 32);
    out.push_str("contains modified or untracked files, use --force to delete");
    out.push('\n');
    out.push('\n');
    out.push_str(&format!(
        "Uncommitted changes ({}; force delete will discard these):",
        total
    ));
    for entry in dirty.iter().take(MAX_DIRTY_FILES_LISTED) {
        out.push('\n');
        out.push_str("  ");
        out.push_str(entry);
    }
    if total > MAX_DIRTY_FILES_LISTED {
        out.push('\n');
        out.push_str(&format!(
            "  ... and {} more",
            total - MAX_DIRTY_FILES_LISTED
        ));
    }
    Some(out)
}

/// Names the submodules whose git dir goes away with `worktree_path` and holds commits that are on
/// no remote. A git dir that cannot be checked counts too.
pub fn unpushed_submodule_message(main_repo: &Path, worktree_path: &Path) -> Option<String> {
    let mut found = Vec::new();
    let inspection = SubmoduleInspection::new();
    match admin_dir(&inspection, main_repo, worktree_path) {
        Ok(Some(admin)) => {
            let initial = initial_head(&admin);
            check_nested_modules(&inspection, &admin, "", initial.as_deref(), &mut found);
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(target: "git.worktree", path = %worktree_path.display(), %error, "cannot locate linked worktree metadata");
            found.push("linked worktree metadata".into());
        }
    }
    check_embedded_submodules(&inspection, worktree_path, "", &mut found);
    (!found.is_empty()).then(|| {
        format!(
            "Kept the worktree: unpushed or unchecked submodule work in {}. Push it, or Force \
             delete (`--force`) to discard it.",
            found.join(", ")
        )
    })
}

fn metadata_kind(path: &Path) -> std::io::Result<Option<std::fs::FileType>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata.file_type())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn cleanup_pointer(base: &Path, path: &Path, prefix: &[u8]) -> anyhow::Result<PathBuf> {
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    const LIMIT: u64 = 16 * 1024;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "Git pointer is not a regular file"
    );
    let mut contents = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut contents)?;
    anyhow::ensure!(
        contents.len() as u64 <= LIMIT,
        "Git pointer exceeds size limit"
    );
    let raw = contents
        .strip_prefix(prefix)
        .ok_or_else(|| anyhow::anyhow!("invalid Git pointer"))?
        .trim_ascii_end();
    anyhow::ensure!(
        !raw.is_empty()
            && !raw
                .iter()
                .copied()
                .any(|byte| matches!(byte, 0 | b'\n' | b'\r')),
        "invalid Git pointer path"
    );
    Ok(base.join(std::ffi::OsStr::from_bytes(raw)))
}

fn canonicalize_checkout(path: &Path) -> std::io::Result<PathBuf> {
    match path.canonicalize() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(canonicalize_or_raw(path)),
        result => result,
    }
}

fn registered_checkout(admin: &Path) -> anyhow::Result<PathBuf> {
    let pointer = cleanup_pointer(admin, &admin.join("gitdir"), b"")?;
    anyhow::ensure!(
        pointer.file_name().is_some_and(|name| name == ".git"),
        "invalid linked worktree back-pointer"
    );
    let checkout = pointer
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing linked checkout path"))?;
    Ok(canonicalize_checkout(checkout)?)
}

fn verify_admin_common_dir(admin: &Path, common: &Path) -> anyhow::Result<()> {
    let registered = cleanup_pointer(admin, &admin.join("commondir"), b"")?.canonicalize()?;
    anyhow::ensure!(
        registered == common,
        "linked worktree common directory does not match"
    );
    Ok(())
}

/// Resolve both directions of the Git registration before inspecting or removing module stores.
/// If the checkout lost its `.git` file, only the parent repository can identify the store.
fn admin_dir(
    inspection: &SubmoduleInspection,
    main_repo: &Path,
    checkout: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let gitfile = checkout.join(".git");
    let forward = match metadata_kind(&gitfile)? {
        Some(kind) if kind.is_file() => Some(cleanup_pointer(checkout, &gitfile, b"gitdir: ")?),
        Some(_) => anyhow::bail!("unexpected checkout .git metadata"),
        None => None,
    };
    let checkout = canonicalize_checkout(checkout)?;
    let parent = match open_repo_at(main_repo) {
        Ok(repo) => repo,
        Err(_) if !main_repo.try_exists()? && !checkout.try_exists()? => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let common = parent.commondir().canonicalize()?;
    let registrations = common.join("worktrees");
    match metadata_kind(&registrations)? {
        Some(kind) if kind.is_dir() => {}
        None if forward.is_none() => return Ok(None),
        _ => anyhow::bail!("linked worktree registrations are unavailable"),
    }
    if let Some(admin) = forward {
        anyhow::ensure!(
            metadata_kind(&admin)?.is_some_and(|kind| kind.is_dir()),
            "linked worktree admin directory is unavailable"
        );
        let admin = admin.canonicalize()?;
        anyhow::ensure!(
            admin.parent() == Some(registrations.as_path()),
            "checkout points outside the parent's registrations"
        );
        anyhow::ensure!(
            registered_checkout(&admin)? == checkout,
            "linked worktree back-pointer does not match the checkout"
        );
        verify_admin_common_dir(&admin, &common)?;
        return Ok(Some(admin));
    }
    let mut matched = None;
    for entry in std::fs::read_dir(registrations)? {
        inspection
            .take_step()
            .ok_or_else(|| anyhow::anyhow!("worktree inspection limit reached"))?;
        let entry = entry?;
        let kind = entry.file_type()?;
        anyhow::ensure!(
            !kind.is_symlink(),
            "unexpected linked worktree registration"
        );
        if !kind.is_dir() {
            continue;
        }
        let admin = entry.path();
        if registered_checkout(&admin)? == checkout {
            anyhow::ensure!(matched.is_none(), "ambiguous linked worktree registration");
            verify_admin_common_dir(&admin, &common)?;
            matched = Some(admin);
        }
    }
    Ok(matched)
}

/// Runs a git dir as its own repository: `--work-tree` overrides a `core.worktree` whose checkout
/// may be gone.
const AS_GIT_DIR: &[&str] = &["--git-dir=.", "--work-tree=."];

const MAX_GITLINKS: usize = 2_048;

struct SubmoduleInspection {
    deadline: Instant,
    bytes: Cell<usize>,
    steps: Cell<usize>,
}

impl SubmoduleInspection {
    fn new() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(15),
            bytes: Cell::new(8 * 1024 * 1024),
            steps: Cell::new(2_048),
        }
    }

    fn take_step(&self) -> Option<()> {
        self.steps.set(self.steps.get().checked_sub(1)?);
        (Instant::now() < self.deadline).then_some(())
    }

    fn git<'a>(&self, dir: &Path, args: impl IntoIterator<Item = &'a str>) -> Option<String> {
        use crate::process::Retain;
        self.take_step()?;
        let mut command = super::command::hardened_git_within(Some(self.deadline))?;
        command
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1");
        let output = crate::process::run_owned_process_group(
            &mut command,
            self.deadline.checked_duration_since(Instant::now())?,
            &tokio_util::sync::CancellationToken::new(),
            [Retain::All(self.bytes.get()), Retain::All(16 * 1024)],
        );
        match output {
            Ok(Some(output)) if output.status.success() && output.stderr.is_empty() => {
                self.bytes
                    .set(self.bytes.get().checked_sub(output.stdout.len())?);
                String::from_utf8(output.stdout).ok()
            }
            _ => {
                tracing::warn!(target: "git.worktree", dir = %dir.display(), "submodule inspection could not finish");
                None
            }
        }
    }

    /// Scan raw tree changes across refs and reflogs, including pushed history and old paths.
    /// Bound time, output bytes and distinct gitlinks, not the number of parent commits.
    fn recorded_gitlinks(&self, repo: &Path, location: &[&str]) -> Option<BTreeSet<String>> {
        if self
            .git(
                repo,
                location
                    .iter()
                    .copied()
                    .chain(["rev-parse", "--is-shallow-repository"]),
            )?
            .trim()
            != "false"
        {
            return None;
        }
        let output = self.git(
            repo,
            location.iter().copied().chain([
                "-c",
                "log.diffMerges=separate",
                "-c",
                "core.quotePath=true",
                "log",
                "HEAD",
                "--all",
                "--reflog",
                "--single-worktree",
                "--full-history",
                "--root",
                "-m",
                "--no-show-signature",
                "--format=",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
                "--",
            ]),
        )?;
        let mut ids = BTreeSet::new();
        for line in output.lines().filter(|line| !line.is_empty()) {
            let (fields, _) = line.strip_prefix(':')?.split_once('\t')?;
            let mut fields = fields.split(' ');
            let (old_mode, new_mode, old, new) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            for (mode, oid) in [(old_mode, old), (new_mode, new)] {
                if mode == "160000" {
                    if !valid_oid(oid) {
                        return None;
                    }
                    ids.insert(oid.to_owned());
                    if ids.len() > MAX_GITLINKS {
                        return None;
                    }
                }
            }
        }
        Some(ids)
    }
}

fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Copy)]
struct InitialTree<'a> {
    repo: &'a Path,
    commit: &'a str,
}

impl InitialTree<'_> {
    fn pin(
        self,
        inspection: &SubmoduleInspection,
        name: &str,
        path: Option<&str>,
    ) -> Option<String> {
        let module_path;
        let path = match path {
            Some(path) => path,
            None => {
                // The Git directory uses the section name, which can differ from the path.
                let blob = format!("{}:.gitmodules", self.commit);
                let key = format!("submodule.{name}.path");
                module_path = inspection.git(
                    self.repo,
                    AS_GIT_DIR.iter().copied().chain([
                        "config",
                        "--no-includes",
                        "--blob",
                        &blob,
                        "--null",
                        "--get",
                        &key,
                    ]),
                )?;
                module_path.strip_suffix('\0')?
            }
        };
        let output = inspection.git(
            self.repo,
            AS_GIT_DIR.iter().copied().chain([
                "--literal-pathspecs",
                "ls-tree",
                "--full-tree",
                "-z",
                self.commit,
                "--",
                path,
            ]),
        )?;
        let (entry, found_path) = output.strip_suffix('\0')?.split_once('\t')?;
        (found_path == path).then_some(())?;
        Some(entry.strip_prefix("160000 commit ")?.to_owned())
    }
}

/// Git dirs under `modules/`. A slash in a module name is distinct from a nested submodule.
fn check_module_dirs(
    inspection: &SubmoduleInspection,
    modules: &Path,
    module_prefix: &str,
    prefix: &str,
    recorded: Option<&BTreeSet<String>>,
    initial: Option<InitialTree<'_>>,
    found: &mut Vec<String>,
) {
    let entries = match std::fs::read_dir(modules) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(target: "git.worktree", dir = %modules.display(), %error, "cannot list submodules");
            found.push(format!("{prefix}*"));
            return;
        }
    };
    for entry in entries {
        if inspection.take_step().is_none() {
            found.push(format!("{prefix}*"));
            return;
        }
        let Ok((entry, kind)) = entry.and_then(|entry| Ok((entry.path(), entry.file_type()?)))
        else {
            found.push(format!("{prefix}*"));
            return;
        };
        if !kind.is_dir() {
            if kind.is_symlink() {
                found.push(format!("{prefix}*"));
            }
            continue;
        }
        let dir = entry;
        let Some(component) = dir.file_name().and_then(|name| name.to_str()) else {
            found.push(format!("{prefix}*"));
            continue;
        };
        let module = format!("{module_prefix}{component}");
        let name = format!("{prefix}{module}");
        let head = match metadata_kind(&dir.join("HEAD")) {
            Ok(head) => head,
            Err(_) => {
                found.push(name);
                continue;
            }
        };
        if head.is_some_and(|kind| kind.is_file()) {
            let pin = check_submodule_git_dir(
                inspection,
                &dir,
                &name,
                recorded,
                || initial?.pin(inspection, &module, None),
                found,
            );
            check_nested_modules(inspection, &dir, &format!("{name}/"), pin.as_deref(), found);
        } else if head.is_some() || !matches!(metadata_kind(&dir.join("objects")), Ok(None)) {
            found.push(name);
        } else {
            check_module_dirs(
                inspection,
                &dir,
                &format!("{module}/"),
                prefix,
                recorded,
                initial,
                found,
            );
        }
    }
}

fn check_nested_modules(
    inspection: &SubmoduleInspection,
    git_dir: &Path,
    prefix: &str,
    initial: Option<&str>,
    found: &mut Vec<String>,
) {
    let modules = git_dir.join("modules");
    match std::fs::symlink_metadata(&modules) {
        Ok(metadata) if metadata.is_dir() => {
            let recorded = inspection.recorded_gitlinks(git_dir, AS_GIT_DIR);
            let tree = initial.map(|commit| InitialTree {
                repo: git_dir,
                commit,
            });
            check_module_dirs(
                inspection,
                &modules,
                "",
                prefix,
                recorded.as_ref(),
                tree,
                found,
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => found.push(format!("{prefix}*")),
    }
}

/// Submodules that keep their git dir inside the checkout instead of under `modules/`.
fn check_embedded_submodules(
    inspection: &SubmoduleInspection,
    checkout: &Path,
    prefix: &str,
    found: &mut Vec<String>,
) {
    const GITLINK: u32 = 0o160000;
    match metadata_kind(&checkout.join(".git")) {
        Ok(Some(kind)) if kind.is_file() || kind.is_dir() => {}
        Ok(None) => return,
        _ => {
            found.push(format!("{prefix}checkout metadata"));
            return;
        }
    }
    let Ok(repo) = open_repo_at(checkout) else {
        found.push(format!("{prefix}checkout metadata"));
        return;
    };
    let Ok(index) = repo.index() else {
        found.push(format!("{prefix}checkout index"));
        return;
    };
    let mut recorded = None;
    let mut initial = None;
    for entry in index.iter().filter(|entry| entry.mode == GITLINK) {
        if inspection.take_step().is_none() {
            found.push(format!("{prefix}*"));
            return;
        }
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            found.push(format!("{prefix}*"));
            continue;
        };
        let submodule = checkout.join(path);
        let git = submodule.join(".git");
        let name = format!("{prefix}{path}");
        let kind = match metadata_kind(&git) {
            Ok(None) => continue,
            Ok(Some(kind)) if kind.is_file() || kind.is_dir() => kind,
            _ => {
                found.push(name);
                continue;
            }
        };
        if kind.is_dir() {
            let recorded =
                recorded.get_or_insert_with(|| inspection.recorded_gitlinks(checkout, &[]));
            let pin = check_submodule_git_dir(
                inspection,
                &git,
                &name,
                recorded.as_ref(),
                || {
                    let commit = initial
                        .get_or_insert_with(|| initial_head(repo.path()))
                        .as_deref()?;
                    InitialTree {
                        repo: repo.path(),
                        commit,
                    }
                    .pin(inspection, &name, Some(path))
                },
                found,
            );
            check_nested_modules(inspection, &git, &format!("{name}/"), pin.as_deref(), found);
        }
        check_embedded_submodules(inspection, &submodule, &format!("{name}/"), found);
    }
}

fn head_log_prefix(git_dir: &Path) -> Option<impl Iterator<Item = std::io::Result<String>>> {
    let log = std::fs::File::open(git_dir.join("logs/HEAD")).ok()?;
    Some(BufReader::new(log.take(16 * 1024)).lines())
}

fn parse_reflog_entry(entry: &str) -> Option<(&str, &str, &str)> {
    let (fields, message) = entry.split_once('\t').unwrap_or((entry, ""));
    let mut fields = fields.split(' ');
    let (old, new) = (fields.next()?, fields.next()?);
    (old.len() == new.len() && valid_oid(old) && valid_oid(new)).then_some((old, new, message))
}

fn initial_head(git_dir: &Path) -> Option<String> {
    let first = head_log_prefix(git_dir)?.next()?.ok()?;
    let (old, new, _) = parse_reflog_entry(&first)?;
    old.bytes().all(|byte| byte == b'0').then(|| new.to_owned())
}

/// Only the clone tip and the first detached checkout can come from submodule initialization.
fn initial_upstream_tips(
    git_dir: &Path,
    parent_pin: impl FnOnce() -> Option<String>,
) -> Option<(String, Option<String>)> {
    let mut entries = head_log_prefix(git_dir)?;
    let first = entries.next()?.ok()?;
    let (old, clone, message) = parse_reflog_entry(&first)?;
    if !old.bytes().all(|byte| byte == b'0') || !message.starts_with("clone: ") {
        return None;
    }
    let pin = entries.next().and_then(Result::ok).and_then(|entry| {
        let (old, new, message) = parse_reflog_entry(&entry)?;
        let (_, target) = message
            .strip_prefix("checkout: moving from ")?
            .split_once(" to ")?;
        if old != clone || target != new || new == clone {
            return None;
        }
        // A later gitlink does not prove that a detached commit came from upstream.
        parent_pin().filter(|pin| pin == new)
    });
    Some((clone.to_owned(), pin))
}

fn check_submodule_git_dir(
    inspection: &SubmoduleInspection,
    git_dir: &Path,
    name: &str,
    recorded: Option<&BTreeSet<String>>,
    parent_pin: impl FnOnce() -> Option<String>,
    found: &mut Vec<String>,
) -> Option<String> {
    let Some(recorded) = recorded else {
        found.push(name.to_string());
        return None;
    };
    let initial_tips = initial_upstream_tips(git_dir, parent_pin);
    let imported_tags = super::submodule_provenance::upstream_tag_commits(git_dir);
    let args = AS_GIT_DIR
        .iter()
        .copied()
        .chain([
            "rev-list",
            "--max-count=1",
            "--ignore-missing",
            "--all",
            "--reflog",
        ])
        .chain(recorded.iter().map(String::as_str))
        .chain(["--not", "--remotes"])
        .chain(
            initial_tips
                .iter()
                .flat_map(|(clone, pin)| std::iter::once(clone.as_str()).chain(pin.as_deref())),
        )
        .chain(imported_tags.iter().map(String::as_str))
        .chain(["--"]);
    if inspection
        .git(git_dir, args)
        .is_none_or(|commits| !commits.is_empty())
    {
        found.push(name.to_string());
    }
    initial_tips.map(|(clone, pin)| pin.unwrap_or(clone))
}

/// Why a delete without force must keep `worktree_path`. Submodule commits come first: the list
/// of dirty files would not tell the user that force also discards them.
pub fn unsaved_work_message(main_repo: &Path, worktree_path: &Path) -> Option<String> {
    unpushed_submodule_message(main_repo, worktree_path)
        .or_else(|| dirty_worktree_message(worktree_path))
}

/// Build an enriched error message for a failed worktree removal. When the
/// failure is caused by uncommitted/untracked files, list the offending paths
/// (capped at `MAX_DIRTY_FILES_LISTED`) so the user can decide whether
/// re-running with "force delete" is safe.
pub fn enrich_worktree_remove_error(stderr: &str, worktree_path: &Path) -> String {
    if !is_dirty_worktree_error(stderr) {
        return stderr.to_string();
    }

    let dirty = list_dirty_files(worktree_path);
    if dirty.is_empty() {
        return stderr.to_string();
    }

    let total = dirty.len();
    let mut out = String::with_capacity(stderr.len() + 64 + total * 32);
    out.push_str(stderr);
    out.push('\n');
    out.push('\n');
    out.push_str(&format!(
        "Uncommitted changes ({}; force delete will discard these):",
        total
    ));
    for entry in dirty.iter().take(MAX_DIRTY_FILES_LISTED) {
        out.push('\n');
        out.push_str("  ");
        out.push_str(entry);
    }
    if total > MAX_DIRTY_FILES_LISTED {
        out.push('\n');
        out.push_str(&format!(
            "  ... and {} more",
            total - MAX_DIRTY_FILES_LISTED
        ));
    }
    out
}

/// Returns true if a `git worktree move`/`remove` stderr indicates the failure
/// was caused by submodules. Git refuses both whenever the worktree's admin dir
/// still holds `modules/<sub>`, which is where a linked worktree's submodule
/// state lives; orphaning it would corrupt the main repo. Note that the refusal
/// keys on that admin dir alone, so `git submodule deinit` does not lift it:
/// only removing `modules/<sub>` does.
pub fn is_submodule_blocker(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("working trees containing submodules cannot be moved or removed")
}

/// Resolve a linked worktree's `.git` pointer to its admin dir.
///
/// The target is resolved against the worktree, since aoe rewrites every
/// managed worktree's pointer to a relative path in `create_worktree` and git
/// itself writes one under `worktree.useRelativePaths`.
pub fn read_linked_worktree_gitdir(worktree_path: &Path) -> Option<PathBuf> {
    let contents = std::fs::read_to_string(worktree_path.join(".git")).ok()?;
    let raw = contents
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:").map(str::trim))?;
    let path = PathBuf::from(raw);
    Some(if path.is_absolute() {
        path
    } else {
        worktree_path.join(path)
    })
}

/// Manual cleanup fallback for the submodule-blocker error. Removes the
/// per-worktree `modules/` directory git would normally orphan, deletes the
/// worktree checkout, then prunes the now-stale entry from the main repo's
/// worktree list. Equivalent to the three-command shell workaround a user
/// would run by hand. Returns the list of errors encountered; empty means
/// success.
pub fn manual_submodule_worktree_cleanup(
    git_wt: &GitWorktree,
    worktree_path: &Path,
    main_repo: &Path,
) -> Vec<String> {
    let mut errors = Vec::new();

    let admin = match admin_dir(&SubmoduleInspection::new(), main_repo, worktree_path) {
        Ok(admin) => admin,
        Err(error) => return registration_cleanup_refusal(&error),
    };
    let receipt = admin
        .as_deref()
        .and_then(super::submodule_provenance::removal_receipt);
    // This path reaps the admin entry with `prune` (below), which skips locked
    // worktrees; unlock first so an aoe-locked entry is actually removed.
    git_wt.unlock_worktree(worktree_path);

    if let Some(admin) = admin {
        let modules_dir = admin.join("modules");
        if modules_dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&modules_dir) {
                tracing::debug!(target: "git.worktree",
                    path = %modules_dir.display(),
                    error = %e,
                    "failed to remove orphaned worktree modules dir"
                );
                errors.push(format!("Submodule cleanup: {}", e));
            } else {
                tracing::debug!(target: "git.worktree",
                    path = %modules_dir.display(),
                    "removed orphaned worktree modules dir"
                );
            }
        }
    }

    if let Err(e) = remove_worktree_dir(worktree_path, main_repo, true) {
        errors.push(format!("Worktree: {}", e));
    }

    if let Err(e) = git_wt.prune_worktrees() {
        errors.push(format!("Worktree: {}", e));
    }
    if errors.is_empty() {
        if let Some(receipt) = receipt {
            receipt.retire_if_gone();
        }
    }

    errors
}

fn registration_cleanup_refusal(error: &dyn std::fmt::Display) -> Vec<String> {
    tracing::warn!(target: "git.worktree", %error, "cannot verify linked worktree registration for cleanup");
    vec!["Could not verify the linked worktree registration. AoE kept the worktree and its submodule data.".into()]
}

/// Check if a git error message indicates a permission problem.
pub fn is_permission_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || lower.contains("access is denied")
}

/// Preclean without starting the managed entrypoint.
/// Blocked cleanup retains the container until host worktree removal succeeds.
#[derive(Debug)]
pub enum SandboxCleanup {
    Cleaned,
    Absent,
    Blocked(String),
}

pub fn cleanup_sandbox_worktree(instance: &Instance) -> SandboxCleanup {
    let container = DockerContainer::from_session_id(&instance.id);
    match container.exists() {
        Ok(true) => {}
        Ok(false) => return SandboxCleanup::Absent,
        Err(e) => {
            tracing::warn!(
                target: "containers.runtime",
                session = %instance.id,
                error = %e,
                "container existence probe failed during worktree cleanup; retaining worktree"
            );
            return SandboxCleanup::Blocked(format!(
                "Cannot inspect {:?} container {} for worktree cleanup at {}: {e}. AoE did not restart the sandbox.",
                container.runtime().kind, container.name, instance.project_path,
            ));
        }
    }
    match container.probe_running() {
        crate::containers::Probe::Running => {}
        crate::containers::Probe::NotRunning => {
            tracing::warn!(
                target: "containers.runtime",
                session = %instance.id,
                "container is stopped; retaining worktree because in-container cleanup is impossible"
            );
            return SandboxCleanup::Blocked(format!(
                "{:?} container {} is stopped. AoE retained it and worktree {} without restarting the sandbox. Repair ownership or remove host-unwritable files with elevated host permissions, then retry purge.",
                container.runtime().kind, container.name, instance.project_path,
            ));
        }
        crate::containers::Probe::Unknown(e) => {
            tracing::warn!(
                target: "containers.runtime",
                session = %instance.id,
                error = %e,
                "container running-state probe failed during worktree cleanup; retaining worktree"
            );
            return SandboxCleanup::Blocked(format!(
                "Cannot prove the running state of {:?} container {} for worktree cleanup at {}: {e}. AoE did not restart the sandbox.",
                container.runtime().kind, container.name, instance.project_path,
            ));
        }
    }
    match container.exec(&["find", ".", "-mindepth", "1", "-delete"]) {
        Ok(output) if output.status.success() => SandboxCleanup::Cleaned,
        Ok(output) => SandboxCleanup::Blocked(format!(
            "Worktree preclean in {:?} container {} at {} exited with {}. AoE did not remove the container or restart the sandbox.",
            container.runtime().kind, container.name, instance.project_path, output.status,
        )),
        Err(error) => SandboxCleanup::Blocked(format!(
            "Worktree preclean in {:?} container {} at {} failed: {error}. AoE did not remove the container or restart the sandbox.",
            container.runtime().kind, container.name, instance.project_path,
        )),
    }
}

/// Remove a managed checkout without exceeding the caller's sandbox permissions.
/// Whole-root cleanup and container removal are independent permissions.
pub(crate) fn remove_managed_worktree(
    git_wt: &GitWorktree,
    worktree_path: &Path,
    main_repo: &Path,
    instance: &Instance,
    options: WorktreeCleanupOptions,
    protection: &[&CleanupProtection],
) -> Result<(), Vec<String>> {
    let WorktreeCleanupOptions {
        force,
        allow_container_removal,
        allow_root_cleanup,
        in_background,
    } = options;
    let mut errors = Vec::new();
    let gitfile = worktree_path.join(".git");
    let has_dot_git = if force {
        gitfile.exists()
    } else {
        metadata_kind(&gitfile)
            .map_err(|error| registration_cleanup_refusal(&error))?
            .is_some()
    };
    // Validate before Git or the fallback can unlock, remove, or prune anything.
    let admin = if force && has_dot_git {
        None
    } else {
        match admin_dir(&SubmoduleInspection::new(), main_repo, worktree_path) {
            Ok(admin) => admin,
            Err(_) if force => None,
            Err(error) => return Err(registration_cleanup_refusal(&error)),
        }
    };

    tracing::debug!(target: "git.worktree",
        path = %worktree_path.display(),
        has_dot_git,
        is_sandboxed = instance.is_sandboxed(),
        force,
        allow_container_removal,
        "worktree cleanup starting"
    );

    let mut worktree_removed = false;

    if !has_dot_git {
        let receipt = admin
            .as_deref()
            .and_then(super::submodule_provenance::removal_receipt);
        // Preclean can leave mount-point debris after removing .git.
        // Without permission to preclean, recursive removal still requires force.
        // Unlock orphaned admin entries before pruning.
        git_wt.unlock_worktree(worktree_path);

        let effective_force = force || (instance.is_sandboxed() && allow_root_cleanup);
        match remove_worktree_dir(worktree_path, main_repo, effective_force) {
            Ok(()) => {
                worktree_removed = true;
            }
            Err(e) => {
                tracing::debug!(target: "git.worktree", error = %e, kind = ?e.kind(), "remove_worktree_dir failed (no .git)");
                if is_permission_error(&e.to_string())
                    && try_sandbox_dir_cleanup(
                        worktree_path,
                        main_repo,
                        instance,
                        allow_container_removal,
                        allow_root_cleanup,
                        &mut errors,
                    )
                {
                    worktree_removed = true;
                } else {
                    errors.push(format!("Worktree: {}", e));
                }
            }
        }
        // `prune` is repo-wide but lock-respecting: it reaps entries whose
        // checkout is missing yet SKIPS locked ones, so an aoe-locked worktree
        // whose checkout is invisible from here (a sibling sandbox, a container
        // mount) is never wrongly reaped (#2414). If this session's own locked
        // entry survives here because its stored path diverged from git's
        // registered path, the scoped self-heal in `delete_branch` reaps it by
        // the exact path git reports for this branch.
        if let Err(e) = git_wt.prune_worktrees() {
            errors.push(format!("Worktree: {}", e));
        } else if worktree_removed {
            if let Some(receipt) = receipt {
                receipt.retire_if_gone();
            }
        }
    } else {
        let removed = if in_background {
            git_wt.remove_worktree_in_background(worktree_path, force)
        } else {
            git_wt.remove_worktree(worktree_path, force)
        };
        match removed {
            Ok(()) => {
                worktree_removed = true;
            }
            Err(e) => {
                let err_str = e.to_string();
                tracing::debug!(target: "git.worktree",
                    error = %err_str,
                    is_perm = is_permission_error(&err_str),
                    is_submodule = is_submodule_blocker(&err_str),
                    "git worktree remove failed"
                );
                // git has no admin entry for this path, so there is nothing
                // for `git worktree remove` to do and re-running can never
                // succeed. The checkout is still on disk (with a dangling
                // `.git` pointer), so finish the job by hand exactly as the
                // missing-`.git` branch above does. Checked before the
                // permission/submodule fallbacks: those recover a live
                // worktree, and this one is not one. See #3171.
                if read_linked_worktree_gitdir(worktree_path).is_some_and(|path| !path.exists())
                    || is_not_a_worktree_error(&err_str)
                {
                    tracing::info!(target: "git.worktree",
                        path = %worktree_path.display(),
                        "git has no worktree entry for this path; removing the leftover directory by hand"
                    );
                    let effective_force = force || (instance.is_sandboxed() && allow_root_cleanup);
                    match remove_worktree_dir(worktree_path, main_repo, effective_force) {
                        Ok(()) => worktree_removed = true,
                        Err(e2) if is_permission_error(&e2.to_string()) => {
                            if try_sandbox_dir_cleanup(
                                worktree_path,
                                main_repo,
                                instance,
                                allow_container_removal,
                                allow_root_cleanup,
                                &mut errors,
                            ) {
                                worktree_removed = true;
                            } else {
                                errors.push(format!("Worktree: {}", e2));
                            }
                        }
                        Err(e2) => errors.push(format!("Worktree: {}", e2)),
                    }
                    if worktree_removed {
                        if let Err(e2) = git_wt.prune_worktrees() {
                            errors.push(format!("Worktree: {}", e2));
                        }
                    }
                }
                // Container cleanup deletes everything including .git, so
                // git worktree remove won't work afterward. Fall back to
                // removing the directory and pruning stale references.
                else if is_permission_error(&err_str)
                    && try_sandbox_dir_cleanup(
                        worktree_path,
                        main_repo,
                        instance,
                        allow_container_removal,
                        allow_root_cleanup,
                        &mut errors,
                    )
                {
                    worktree_removed = true;
                    if let Err(e2) = git_wt.prune_worktrees() {
                        errors.push(format!("Worktree: {}", e2));
                    }
                } else if is_submodule_blocker(&err_str) {
                    // The only way past this refusal is removing the admin
                    // `modules/<sub>` dir, which is what the manual teardown
                    // does. `git submodule deinit` leaves that dir behind, so
                    // it cannot serve as a pre-step here.
                    let manual_errors =
                        manual_submodule_worktree_cleanup(git_wt, worktree_path, main_repo);
                    if manual_errors.is_empty() {
                        worktree_removed = true;
                    } else {
                        errors.push(format!(
                            "Worktree: {}",
                            enrich_worktree_remove_error(&err_str, worktree_path)
                        ));
                        for me in manual_errors {
                            errors.push(me);
                        }
                    }
                } else {
                    errors.push(format!(
                        "Worktree: {}",
                        enrich_worktree_remove_error(&err_str, worktree_path)
                    ));
                }
            }
        }
    }

    if worktree_removed {
        prune_empty_parent_dirs(worktree_path, main_repo, protection);
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Recover a permission failure only when whole-root cleanup and container removal are allowed.
fn try_sandbox_dir_cleanup(
    worktree_path: &Path,
    main_repo: &Path,
    instance: &Instance,
    allow_container_removal: bool,
    allow_root_cleanup: bool,
    errors: &mut Vec<String>,
) -> bool {
    if !instance.is_sandboxed() {
        return false;
    }
    if !allow_container_removal || !allow_root_cleanup {
        tracing::debug!(target: "git.worktree", "sandbox fallback exceeds caller cleanup permissions");
        return false;
    }

    match cleanup_sandbox_worktree(instance) {
        crate::git::cleanup::SandboxCleanup::Cleaned => {}
        crate::git::cleanup::SandboxCleanup::Absent => {}
        crate::git::cleanup::SandboxCleanup::Blocked(reason) => {
            errors.push(reason);
            return false;
        }
    }

    let container = DockerContainer::from_session_id(&instance.id);
    if let crate::containers::Teardown::Failed(error) = container.teardown(&instance.id) {
        tracing::debug!(target: "git.worktree", %error, "container removal failed; cleanup retained");
        return false;
    }

    match remove_worktree_dir(worktree_path, main_repo, true) {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!(target: "git.worktree", error = %e, kind = ?e.kind(), "remove_worktree_dir failed after cleanup");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_support::{repo_with_nested_submodules, run_git};

    fn submodule_worktree(repo: &Path) -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        run_git(
            repo,
            &[
                "worktree",
                "add",
                "--quiet",
                tmp.path().to_str().unwrap(),
                "feature",
            ],
        );
        run_git(
            tmp.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
                "--quiet",
            ],
        );
        tmp
    }

    #[test]
    fn submodule_cleanup_checks_both_ends_of_the_registration() {
        let dirs = repo_with_nested_submodules("feature", Path::new("sub"));
        let repo = dirs[0].path();
        let wt = submodule_worktree(repo);
        let checkout = wt.path();
        let gitfile = checkout.join(".git");
        let forward = std::fs::read(&gitfile).unwrap();
        let admin = read_linked_worktree_gitdir(checkout).unwrap();
        let gitdir = admin.join("gitdir");
        let common = admin.join("commondir");
        let original_back = std::fs::read(&gitdir).unwrap();
        let original_common = std::fs::read(&common).unwrap();
        assert!(unpushed_submodule_message(repo, checkout).is_none());

        std::fs::remove_file(&gitfile).unwrap();
        assert_eq!(
            admin_dir(&SubmoduleInspection::new(), repo, checkout).unwrap(),
            Some(admin.canonicalize().unwrap())
        );
        std::fs::create_dir(&gitfile).unwrap();
        assert!(unpushed_submodule_message(repo, checkout)
            .is_some_and(|msg| msg.contains("linked worktree metadata")));
        assert!(admin.join("modules/fixture/objects").is_dir());
        std::fs::remove_dir(&gitfile).unwrap();
        std::fs::write(&gitfile, forward).unwrap();
        std::fs::write(&gitdir, format!("{}\n", repo.join(".git").display())).unwrap();
        assert!(unpushed_submodule_message(repo, checkout)
            .is_some_and(|msg| msg.contains("linked worktree metadata")));
        std::fs::remove_file(&gitdir).unwrap();
        assert!(unpushed_submodule_message(repo, checkout)
            .is_some_and(|msg| msg.contains("linked worktree metadata")));
        std::fs::write(&gitdir, original_back).unwrap();
        std::fs::write(&common, format!("{}\n", dirs[1].path().display())).unwrap();
        assert!(unpushed_submodule_message(repo, checkout)
            .is_some_and(|msg| msg.contains("linked worktree metadata")));
        std::fs::write(&common, original_common).unwrap();
        assert!(unpushed_submodule_message(repo, checkout).is_none());
    }

    #[test]
    fn submodule_cleanup_does_not_accept_an_unregistered_admin_directory() {
        let dirs = repo_with_nested_submodules("feature", Path::new("sub"));
        let repo = dirs[0].path();
        let wt = submodule_worktree(repo);
        let outside = tempfile::TempDir::new().unwrap();
        let admin = read_linked_worktree_gitdir(wt.path()).unwrap();
        let moved = outside.path().join("admin");
        assert!(unpushed_submodule_message(repo, wt.path()).is_none());
        std::fs::rename(admin, &moved).unwrap();
        std::fs::write(
            wt.path().join(".git"),
            format!("gitdir: {}\n", moved.display()),
        )
        .unwrap();
        assert!(unpushed_submodule_message(repo, wt.path())
            .is_some_and(|msg| msg.contains("linked worktree metadata")));
        assert!(moved.join("modules/fixture/objects").is_dir());
    }

    #[test]
    fn submodule_cleanup_keeps_stores_with_missing_head_or_unreadable_checkout_metadata() {
        let dirs = repo_with_nested_submodules("feature", Path::new("sub"));
        let repo = dirs[0].path();
        let wt = submodule_worktree(repo);
        let admin = read_linked_worktree_gitdir(wt.path()).unwrap();
        let module = admin.join("modules/fixture");
        run_git(wt.path(), &["submodule", "deinit", "-f", "--", "sub"]);
        assert!(unpushed_submodule_message(repo, wt.path()).is_none());
        let head = std::fs::read(module.join("HEAD")).unwrap();
        std::fs::remove_file(module.join("HEAD")).unwrap();
        assert!(
            unpushed_submodule_message(repo, wt.path()).is_some_and(|msg| msg.contains("fixture"))
        );
        assert!(module.join("objects").is_dir());
        std::fs::write(module.join("HEAD"), head).unwrap();
        std::fs::remove_dir(wt.path().join("sub")).unwrap();
        // A non-directory ancestor makes probing the embedded .git fail with ENOTDIR,
        // not NotFound. Boolean path probes erase that distinction.
        std::fs::write(wt.path().join("sub"), b"not a checkout").unwrap();
        assert!(unpushed_submodule_message(repo, wt.path())
            .is_some_and(|msg| msg.contains("work in sub.")));
    }

    #[test]
    fn pushed_parent_ancestor_protects_a_gitlink_only_commit() {
        let dirs = repo_with_nested_submodules("feature", Path::new("sub"));
        let repo = dirs[0].path();
        let sub = repo.join("sub");
        let base = run_git(&sub, &["rev-parse", "HEAD"]);
        run_git(
            &sub,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "commit",
                "--allow-empty",
                "-qm",
                "local submodule work",
            ],
        );
        let local = run_git(&sub, &["rev-parse", "HEAD"]);
        run_git(
            repo,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "commit",
                "-qam",
                "record the submodule",
            ],
        );
        let ancestor = run_git(repo, &["rev-parse", "HEAD"]);
        let base_entry = format!("160000,{},sub", base.trim());
        run_git(repo, &["update-index", "--cacheinfo", &base_entry]);
        run_git(
            repo,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "commit",
                "-qm",
                "restore upstream pin",
            ],
        );
        run_git(
            repo,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "commit",
                "--allow-empty",
                "-qm",
                "inherit the pin",
            ],
        );
        run_git(repo, &["branch", "-f", "feature", "HEAD"]);
        run_git(repo, &["update-ref", "refs/remotes/origin/feature", "HEAD"]);
        let wt = submodule_worktree(repo);
        let checkout = wt.path().join("sub");
        // Supply the object without leaving a ref or reflog entry to it in the module store.
        run_git(
            &checkout,
            &["fetch", "--no-tags", sub.to_str().unwrap(), local.trim()],
        );
        assert!(!run_git(wt.path(), &["reflog", "--format=%H", "HEAD"]).contains(ancestor.trim()));
        assert!(run_git(
            &checkout,
            &["rev-list", "--all", "--reflog", "--not", "--remotes"]
        )
        .is_empty());
        assert_eq!(
            run_git(repo, &["rev-parse", "feature~2:sub"]).trim(),
            local.trim()
        );
        assert!(
            unpushed_submodule_message(repo, wt.path()).is_some_and(|msg| msg.contains("fixture"))
        );
    }

    #[test]
    fn clean_submodule_does_not_block_deletion_in_a_large_parent_history() {
        let dirs = repo_with_nested_submodules("feature", Path::new("sub"));
        let path = dirs[0].path();
        let repo = git2::Repository::open(path).unwrap();
        let mut tip = repo.head().unwrap().target().unwrap();
        for seq in 0..20_001 {
            tip = crate::git::test_support::commit(
                &repo,
                None,
                &[("history.txt", seq.to_string().as_bytes())],
                &[tip],
                Some(1_000_000 + i64::from(seq)),
            );
        }
        let tip = tip.to_string();
        run_git(path, &["update-ref", "refs/heads/feature", &tip]);
        run_git(path, &["update-ref", "refs/remotes/origin/feature", &tip]);
        let wt = submodule_worktree(path);

        let refusal = unsaved_work_message(path, wt.path());
        assert!(
            refusal.is_none(),
            "clean submodule was retained: {refusal:?}"
        );
    }

    #[test]
    fn incomplete_history_budget_keeps_even_a_clean_module_store() {
        let dirs = repo_with_nested_submodules("feature", Path::new("sub"));
        let repo = dirs[0].path();
        let wt = submodule_worktree(repo);
        let admin = read_linked_worktree_gitdir(wt.path()).unwrap();
        let initial = initial_head(&admin).unwrap();
        let mut found = Vec::new();
        let inspection = SubmoduleInspection::new();
        inspection.bytes.set(64);
        check_nested_modules(&inspection, &admin, "", Some(&initial), &mut found);
        assert_eq!(found, ["fixture"]);
        assert!(unpushed_submodule_message(repo, wt.path()).is_none());
    }

    #[test]
    fn test_remove_worktree_dir_refuses_same_as_main_repo() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path();
        let result = remove_worktree_dir(path, path, false);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("refusing to delete"));
        assert!(path.exists());
    }

    // Missing `.git` permits recursive sandbox cleanup only for an unshared root.
    #[test]
    fn test_remove_managed_worktree_sandboxed_clears_only_unshared_root_cruft() {
        use crate::session::{Instance, SandboxInfo};

        for allow_root_cleanup in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let main_repo = tmp.path().join("main");
            let worktree_path = tmp.path().join("worktree");
            std::fs::create_dir(&main_repo).unwrap();

            let repo = git2::Repository::init(&main_repo).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();

            let status = std::process::Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-b",
                    "feature/cruft",
                    worktree_path.to_str().unwrap(),
                ])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "git worktree add failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );

            // Model mount-point leftovers after the in-container preclean.
            std::fs::remove_file(worktree_path.join(".git")).unwrap();
            std::fs::create_dir(worktree_path.join("target")).unwrap();
            std::fs::create_dir(worktree_path.join("node_modules")).unwrap();
            std::fs::create_dir(worktree_path.join(".venv")).unwrap();

            let mut instance = Instance::new("Test", worktree_path.to_str().unwrap());
            instance.sandbox_info = Some(SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "alpine".to_string(),
                container_name: "aoe-cruft-doesnotexist".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });

            let git_wt = GitWorktree::new(main_repo.clone()).unwrap();
            let result = remove_managed_worktree(
                &git_wt,
                &worktree_path,
                &main_repo,
                &instance,
                WorktreeCleanupOptions {
                    force: false,
                    allow_container_removal: true,
                    allow_root_cleanup,
                    in_background: false,
                },
                &[&CleanupProtection::default()],
            );

            if allow_root_cleanup {
                assert!(result.is_ok(), "sandbox cleanup failed: {result:?}");
                assert!(!worktree_path.exists());
            } else {
                assert!(result.is_err());
                assert!(worktree_path.join("target").is_dir());
                assert!(worktree_path.join("node_modules").is_dir());
                assert!(worktree_path.join(".venv").is_dir());
            }
        }
    }

    // A missing forward pointer does not make an incomplete registration safe to remove.
    #[test]
    fn non_force_removal_keeps_checkout_and_locked_unverified_registration() {
        let (repo, _) = init_repo_with_commit();
        let parent = tempfile::tempdir().unwrap();
        let checkout = parent.path().join("checkout");
        let path = checkout.to_str().unwrap();
        run_git(
            repo.path(),
            &["worktree", "add", "--lock", "-b", "retained", path],
        );
        let admin = read_linked_worktree_gitdir(&checkout).unwrap();
        let objects = admin.join("modules/example/objects");
        std::fs::create_dir_all(&objects).unwrap();
        let common = admin.join("commondir");
        std::fs::remove_file(common).unwrap();
        std::fs::remove_file(checkout.join(".git")).unwrap();
        let git_wt = GitWorktree::new(repo.path().to_path_buf()).unwrap();
        let instance = Instance::new("Test", path);
        let result = remove_managed_worktree(
            &git_wt,
            &checkout,
            repo.path(),
            &instance,
            WorktreeCleanupOptions {
                force: false,
                allow_container_removal: false,
                allow_root_cleanup: false,
                in_background: false,
            },
            &[&CleanupProtection::default()],
        );

        assert!(result.unwrap_err()[0].contains("verify the linked worktree registration"));
        assert!(checkout.is_dir());
        assert!(admin.join("locked").is_file());
        assert!(objects.is_dir());
    }

    // A non-sandboxed purge cannot recursively remove a leftover nonempty directory.
    #[test]
    fn test_remove_managed_worktree_non_sandboxed_preserves_strict_dir_check() {
        use crate::session::Instance;

        let tmp = tempfile::TempDir::new().unwrap();
        let main_repo = tmp.path().join("main");
        let worktree_path = tmp.path().join("worktree");
        std::fs::create_dir(&main_repo).unwrap();

        let repo = git2::Repository::init(&main_repo).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        let status = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                "-b",
                "feature/no-sandbox-cruft",
                worktree_path.to_str().unwrap(),
            ])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        assert!(status.status.success());

        std::fs::remove_file(worktree_path.join(".git")).unwrap();
        std::fs::create_dir(worktree_path.join("target")).unwrap();

        // No sandbox_info: instance.is_sandboxed() is false.
        let instance = Instance::new("Test", worktree_path.to_str().unwrap());

        let git_wt = GitWorktree::new(main_repo.clone()).unwrap();
        let result = remove_managed_worktree(
            &git_wt,
            &worktree_path,
            &main_repo,
            &instance,
            WorktreeCleanupOptions {
                force: false,
                allow_container_removal: false,
                allow_root_cleanup: true,
                in_background: false,
            },
            &[&CleanupProtection::default()],
        );

        assert!(
            result.is_err(),
            "non-sandboxed removal must NOT silently force-clear leftover dirs"
        );
        assert!(
            worktree_path.exists(),
            "worktree dir should still exist after strict failure"
        );
    }

    #[test]
    fn test_manual_submodule_worktree_cleanup_removes_modules_dir() {
        // Build a main repo + a linked-worktree layout by hand: main repo has
        // `.git/worktrees/feature-foo/modules/<sub>` (the orphaned submodule
        // state git refuses to leave behind), and the worktree has a `.git`
        // file pointing back to that entry. The manual fallback should clear
        // the modules dir, the worktree checkout, and prune the stale entry.
        let dir = tempfile::TempDir::new().unwrap();
        let main_repo = dir.path().join("main");
        std::fs::create_dir_all(&main_repo).unwrap();
        let repo = git2::Repository::init(&main_repo).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        let modules_dir = main_repo.join(".git/worktrees/feature-foo/modules/sub");
        std::fs::create_dir_all(&modules_dir).unwrap();
        std::fs::write(modules_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let wt = dir.path().join("feature-foo");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!(
                "gitdir: {}\n",
                main_repo.join(".git/worktrees/feature-foo").display()
            ),
        )
        .unwrap();

        let admin = main_repo.join(".git/worktrees/feature-foo");
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let git_wt = GitWorktree::new(main_repo.clone()).unwrap();
        let errors = manual_submodule_worktree_cleanup(&git_wt, &wt, &main_repo);

        assert!(
            errors.is_empty(),
            "expected clean cleanup, got: {:?}",
            errors
        );
        assert!(!modules_dir.exists(), "modules dir should be removed");
        assert!(!wt.exists(), "worktree dir should be removed");
    }

    /// A trashed worktree whose git admin entry went missing (pruned, or the
    /// main repo re-cloned) keeps its checkout and a now-dangling `.git`
    /// pointer on disk. `git worktree remove` refuses with "is not a working
    /// tree", which is unfixable by retrying: before #3171 that error fell
    /// through to the generic arm, so `remove_managed_worktree` failed and
    /// the hourly trash auto-purge re-failed on the same session forever
    /// (observed retrying every hour with no progress). The recovery is to
    /// delete the leftover directory by hand and prune, the same as a
    /// missing `.git`.
    #[test]
    fn test_remove_managed_worktree_recovers_from_missing_admin_entry() {
        use crate::session::Instance;

        let tmp = tempfile::TempDir::new().unwrap();
        let main_repo = tmp.path().join("main");
        let worktree_path = tmp.path().join("trashed");
        std::fs::create_dir(&main_repo).unwrap();

        let repo = git2::Repository::init(&main_repo).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        let status = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                "-b",
                "feature/orphaned-admin-entry",
                worktree_path.to_str().unwrap(),
            ])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );

        // Orphan the checkout: drop git's admin entry while leaving the
        // worktree (and its `.git` pointer file) on disk. This is the exact
        // state that makes both `worktree unlock` and `worktree remove`
        // report "is not a working tree".
        let admin = main_repo.join(".git/worktrees");
        std::fs::remove_dir_all(&admin).unwrap();
        assert!(
            worktree_path.join(".git").exists(),
            "test must exercise the has_dot_git branch"
        );

        let instance = Instance::new("Test", worktree_path.to_str().unwrap());
        let git_wt = GitWorktree::new(main_repo.clone()).unwrap();

        // force=true mirrors the auto-purge, which forces removal so a dirty
        // tree can't pin an expired session in the trash forever.
        let result = remove_managed_worktree(
            &git_wt,
            &worktree_path,
            &main_repo,
            &instance,
            WorktreeCleanupOptions {
                force: true,
                allow_container_removal: false,
                allow_root_cleanup: true,
                in_background: false,
            },
            &[&CleanupProtection::default()],
        );

        assert!(
            result.is_ok(),
            "orphaned admin entry must not fail removal: {:?}",
            result
        );
        assert!(
            !worktree_path.exists(),
            "leftover worktree dir should be gone"
        );

        // Idempotent: the purge may re-run before its registry entry drains.
        let again = remove_managed_worktree(
            &git_wt,
            &worktree_path,
            &main_repo,
            &instance,
            WorktreeCleanupOptions {
                force: true,
                allow_container_removal: false,
                allow_root_cleanup: true,
                in_background: false,
            },
            &[&CleanupProtection::default()],
        );
        assert!(again.is_ok(), "second removal must be a no-op: {:?}", again);
    }

    fn init_repo_with_commit() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let excludes = dir.path().join(".git/empty-excludes");
        std::fs::write(&excludes, "").unwrap();
        assert!(std::process::Command::new("git")
            .args(["config", "--file"])
            .arg(dir.path().join(".git/config"))
            .arg("core.excludesfile")
            .arg(&excludes)
            .status()
            .unwrap()
            .success());
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = {
            let mut index = repo.index().unwrap();
            index.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    #[test]
    fn test_dirty_worktree_message_some_when_untracked() {
        let (_dir, repo_path) = init_repo_with_commit();
        std::fs::write(repo_path.join("scratch.log"), "data").unwrap();

        let msg =
            dirty_worktree_message(&repo_path).expect("dirty worktree should produce message");
        assert!(
            msg.contains("modified or untracked files"),
            "message should describe dirty state: {}",
            msg
        );
        assert!(
            msg.contains("--force"),
            "message should mention --force: {}",
            msg
        );
        assert!(
            msg.contains("scratch.log"),
            "message should list the dirty path: {}",
            msg
        );
    }

    /// `on_create` hooks sometimes drop a sibling repo next to the worktree
    /// (e.g. an OSS pin clone). After deleting the worktree, that sibling
    /// keeps the wrapper non-empty and we MUST leave it alone.
    #[test]
    fn test_prune_empty_parent_dirs_preserves_non_empty_wrapper() {
        let dir = tempfile::TempDir::new().unwrap();
        let main_repo = dir.path().join("clawbolt-premium");
        let base = dir.path().join("clawbolt-premium-worktrees");
        let branch_dir = base.join("feature-foo");
        let worktree = branch_dir.join("clawbolt-premium");
        let sibling = branch_dir.join("clawbolt"); // orphan from on_create hook
        std::fs::create_dir_all(&main_repo).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("README.md"), "oss pin").unwrap();

        std::fs::remove_dir_all(&worktree).unwrap();

        prune_empty_parent_dirs(&worktree, &main_repo, &[&CleanupProtection::default()]);

        assert!(
            branch_dir.exists(),
            "wrapper must survive non-empty sibling"
        );
        assert!(sibling.exists(), "sibling repo must not be touched");
    }

    /// Default template `../{repo-name}-worktrees/{branch}` keeps the
    /// `<repo>-worktrees` base shared across multiple sessions. If another
    /// branch's worktree is still there, we must stop at the base.
    #[test]
    fn test_prune_empty_parent_dirs_stops_at_shared_base() {
        let dir = tempfile::TempDir::new().unwrap();
        let main_repo = dir.path().join("clawbolt-premium");
        let base = dir.path().join("clawbolt-premium-worktrees");
        let deleted_wt = base.join("feature-foo");
        let other_wt = base.join("feature-bar");
        std::fs::create_dir_all(&main_repo).unwrap();
        std::fs::create_dir_all(&deleted_wt).unwrap();
        std::fs::create_dir_all(&other_wt).unwrap();

        std::fs::remove_dir(&deleted_wt).unwrap();

        prune_empty_parent_dirs(&deleted_wt, &main_repo, &[&CleanupProtection::default()]);

        assert!(base.exists(), "shared base must survive other worktrees");
        assert!(other_wt.exists(), "other worktree must be untouched");
    }

    #[cfg(unix)]
    #[test]
    fn parent_pruning_preserves_the_survivors_symlink_traversal() {
        let root = tempfile::tempdir().unwrap();
        let main_repo = root.path().join("main");
        let real = root.path().join("real");
        let alias = root.path().join("alias");
        for path in [&main_repo, &real.join("empty"), &real.join("peer")] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let owner = Instance::new("peer", alias.join("empty/../peer").to_str().unwrap());
        let protection = CleanupProtection::new([&owner]).unwrap();
        prune_empty_parent_dirs(&alias.join("empty/deleted"), &main_repo, &[&protection]);
        assert!(
            std::path::Path::new(&owner.project_path).is_dir(),
            "pruning broke the surviving session cwd"
        );
    }

    /// Bare-repo template `./{branch}` puts the worktree inside the main repo.
    /// We must never remove the main repo or any of its ancestors.
    #[test]
    fn test_prune_empty_parent_dirs_refuses_to_climb_into_main_repo() {
        let dir = tempfile::TempDir::new().unwrap();
        let main_repo = dir.path().join("bare-repo");
        let worktree = main_repo.join("feature-foo");
        std::fs::create_dir_all(&worktree).unwrap();

        std::fs::remove_dir(&worktree).unwrap();

        prune_empty_parent_dirs(&worktree, &main_repo, &[&CleanupProtection::default()]);

        assert!(main_repo.exists(), "main repo must be untouched");
    }

    /// If the wrapper isn't actually empty for any reason (race, leftover
    /// metadata file, FS quirk), `remove_dir` returns ENOTEMPTY and we stop.
    /// Don't ever fall through to recursive deletion.
    #[test]
    fn test_prune_empty_parent_dirs_never_recurses() {
        let dir = tempfile::TempDir::new().unwrap();
        let main_repo = dir.path().join("repo");
        let wrapper = dir.path().join("wrapper");
        let worktree = wrapper.join("wt");
        let stray = wrapper.join("DS_Store_or_similar");
        std::fs::create_dir_all(&main_repo).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(&stray, "junk").unwrap();

        std::fs::remove_dir(&worktree).unwrap();

        prune_empty_parent_dirs(&worktree, &main_repo, &[&CleanupProtection::default()]);

        assert!(wrapper.exists(), "wrapper with stray file must survive");
        assert!(stray.exists(), "stray file must not be touched");
    }
}
