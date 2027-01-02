//! Clone-time tag receipts live in owner-only app state, never in the checkout
//! or Git config. Version 1 is additive: old worktrees have no receipt and are
//! not backfilled. A worktree move (including Trash/Restore) keeps its checkout
//! and Git admin directory identities, so it needs no metadata rewrite.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use git2::{Oid, Repository};
use serde::{Deserialize, Serialize};

use super::open_repo_at;
use crate::util::secure_store::{check_path_security, write_private};

const SCHEMA: u32 = 1;
const STORE: &str = "submodule-provenance";
const MAX_RECEIPT_BYTES: usize = 512 * 1024;
const MAX_POINTER_BYTES: usize = 4096;
const MAX_GITMODULES_BYTES: usize = 1024 * 1024;
const MAX_STORES: usize = 128;
const MAX_DEPTH: usize = 24;
const MAX_TAGS_PER_STORE: usize = 256;
const MAX_PACKED_REFS_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    device: u64,
    inode: u64,
    birth: SystemTime,
}

impl Identity {
    fn directory(path: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_dir(), "not a physical directory");
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            birth: meta.created().context("directory birth is not available")?,
        })
    }

    fn receipt_name(self) -> Result<String> {
        let birth = self.birth.duration_since(UNIX_EPOCH)?;
        Ok(format!(
            "{}-{}-{}-{:09}.json",
            self.device,
            self.inode,
            birth.as_secs(),
            birth.subsec_nanos()
        ))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Subject {
    admin: Identity,
    common: Identity,
    checkout: Identity,
    commit: String,
    tree: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: u32,
    subject: Subject,
    modules: Vec<Module>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Module {
    // Relative to the linked-worktree admin directory, not the checkout.
    relative: PathBuf,
    git: Identity,
    objects: Identity,
    tags: Vec<Tag>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tag {
    name: String,
    object: String,
    commit: String,
}

fn absent(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

fn app_dir(create: bool) -> Result<PathBuf> {
    #[cfg(test)]
    {
        let _ = create;
        TEST_APP_DIR
            .with_borrow(Clone::clone)
            .context("no isolated test provenance store")
    }
    #[cfg(not(test))]
    {
        if create {
            crate::session::get_app_dir()
        } else {
            crate::session::get_app_dir_path()
        }
    }
}

fn owned_directory(path: &Path, forbidden_modes: u32) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir()
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.mode() & forbidden_modes == 0,
        "unsafe provenance directory"
    );
    Ok(())
}

fn receipt_dir(app: &Path, create: bool) -> Result<PathBuf> {
    owned_directory(app, 0o022)?;
    let directory = app.join(STORE);
    if create {
        match DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    owned_directory(&directory, 0o077)?;
    Ok(directory)
}

fn open_regular(path: &Path, limit: usize) -> Result<(File, fs::Metadata)> {
    let before = fs::symlink_metadata(path)?;
    ensure!(before.is_file(), "not a regular file");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.len() <= limit as u64
            && (before.dev(), before.ino()) == (meta.dev(), meta.ino()),
        "file changed or exceeds provenance limit"
    );
    Ok((file, meta))
}

fn read_bounded(file: File, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "provenance input exceeds limit");
    Ok(bytes)
}

fn receipt_at(admin: &Path) -> Result<(PathBuf, Receipt)> {
    let identity = Identity::directory(admin)?;
    let path = receipt_dir(&app_dir(false)?, false)?.join(identity.receipt_name()?);
    check_path_security(&path)?;
    let (file, meta) = open_regular(&path, MAX_RECEIPT_BYTES)?;
    ensure!(
        meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o077 == 0,
        "unsafe provenance file"
    );
    let receipt: Receipt = serde_json::from_slice(&read_bounded(file, MAX_RECEIPT_BYTES)?)?;
    ensure!(
        receipt.schema == SCHEMA
            && receipt.subject.admin == identity
            && receipt.modules.len() <= MAX_STORES,
        "receipt is not for this worktree registration"
    );
    Ok((path, receipt))
}

fn link_path(base: &Path, link: &Path, prefix: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let (file, _) = open_regular(link, MAX_POINTER_BYTES)?;
    let contents = read_bounded(file, MAX_POINTER_BYTES)?;
    let raw = contents
        .strip_prefix(prefix)
        .context("unexpected Git pointer")?
        .trim_ascii_end();
    ensure!(!raw.is_empty(), "empty Git pointer");
    Ok(base.join(std::ffi::OsStr::from_bytes(raw)))
}

// Derive the checkout from the current Git backlink, including repaired relative
// paths. Bind the physical checkout and its backlink in both directions. The
// initial commit/tree pair itself lives in the receipt, not a mutable reflog.
fn resolve_subject(admin: &Path, commit: Oid) -> Result<(Subject, Repository)> {
    let gitfile = link_path(admin, &admin.join("gitdir"), b"")?;
    ensure!(gitfile.file_name().is_some_and(|name| name == ".git"));
    let checkout = gitfile
        .parent()
        .context("missing worktree")?
        .canonicalize()?;
    let pointer = link_path(&checkout, &checkout.join(".git"), b"gitdir: ")?;
    ensure!(pointer.canonicalize()? == admin, "worktree pointer changed");
    let repo = open_repo_at(&checkout)?;
    let common = repo.commondir().canonicalize()?;
    ensure!(
        repo.path().canonicalize()? == admin
            && admin.parent() == Some(common.join("worktrees").as_path()),
        "not this common repository's linked-worktree registration"
    );
    let subject = Subject {
        admin: Identity::directory(admin)?,
        common: Identity::directory(&common)?,
        checkout: Identity::directory(&checkout)?,
        commit: commit.to_string(),
        tree: repo.find_commit(commit)?.tree_id().to_string(),
    };
    Ok((subject, repo))
}

/// The worktree registration and initial tree sampled before the first module
/// update. The caller must own a never-published worktree, have a successful
/// `git worktree add`, and run the eligible recursive update before finishing.
pub(super) struct Initialization {
    admin: PathBuf,
    subject: Subject,
}

impl Initialization {
    pub(super) fn begin(main: &Path, checkout: &Path) -> Option<Self> {
        Self::inspect(main, checkout).ok()
    }

    fn inspect(main: &Path, checkout: &Path) -> Result<Self> {
        let checkout = checkout.canonicalize()?;
        let repo = open_repo_at(&checkout)?;
        let admin = repo.path().canonicalize()?;
        let common = open_repo_at(main)?.commondir().canonicalize()?;
        ensure!(admin.parent() == Some(common.join("worktrees").as_path()));
        ensure!(
            absent(&admin.join("modules")),
            "a module store already exists"
        );
        let (subject, registered) = resolve_subject(&admin, repo.head()?.peel_to_commit()?.id())?;
        ensure!(
            registered
                .workdir()
                .context("not a linked checkout")?
                .canonicalize()?
                == checkout,
            "worktree registration changed"
        );
        Ok(Self { admin, subject })
    }

    /// Publish once, only after the entire recursive initialization succeeded.
    /// A failed proof or write leaves the ordinary conservative deletion policy.
    pub(super) fn finish(self) -> Result<()> {
        let commit = Oid::from_str(&self.subject.commit)?;
        let (subject, repo) = resolve_subject(&self.admin, commit)?;
        ensure!(subject == self.subject && repo.head()?.peel_to_commit()?.id() == commit);
        let mut modules = Vec::new();
        collect_modules(&repo, commit, &self.admin, &self.admin, 0, &mut modules)?;
        if modules.iter().all(|module| module.tags.is_empty()) {
            return Ok(());
        }
        let (checked, repo) = resolve_subject(&self.admin, commit)?;
        ensure!(checked == subject && repo.head()?.peel_to_commit()?.id() == commit);
        for module in &modules {
            ensure!(module.matches(&self.admin.join(&module.relative))?);
        }
        let app = app_dir(true)?;
        let directory = receipt_dir(&app, true)?;
        let directory = directory.canonicalize()?;
        ensure!(
            !directory.starts_with(&self.admin)
                && !directory
                    .starts_with(repo.workdir().context("missing worktree")?.canonicalize()?)
                && !directory.starts_with(repo.commondir().canonicalize()?),
            "provenance store is inside the Git resource"
        );
        let path = directory.join(subject.admin.receipt_name()?);
        ensure!(absent(&path), "worktree already has a receipt");
        let bytes = serde_json::to_vec(&Receipt {
            schema: SCHEMA,
            subject,
            modules,
        })?;
        ensure!(
            bytes.len() <= MAX_RECEIPT_BYTES,
            "provenance input exceeds limit"
        );
        write_private(&path, &bytes)
    }
}

fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

impl Module {
    fn matches(&self, dir: &Path) -> Result<bool> {
        Ok(dir.canonicalize()? == dir
            && Identity::directory(dir)? == self.git
            && Identity::directory(&dir.join("objects"))? == self.objects
            && absent(&dir.join("commondir"))
            && absent(&dir.join("objects/info/alternates"))
            && absent(&dir.join("objects/info/http-alternates")))
    }
}

fn collect_modules(
    repo: &Repository,
    commit: Oid,
    admin: &Path,
    git: &Path,
    depth: usize,
    modules: &mut Vec<Module>,
) -> Result<()> {
    ensure!(depth <= MAX_DEPTH, "too many nested submodules");
    let tree = repo.find_commit(commit)?.tree()?;
    let workdir = repo
        .workdir()
        .context("missing module worktree")?
        .canonicalize()?;
    let gitmodules = Path::new(".gitmodules");
    match tree.get_path(gitmodules) {
        Ok(entry) => {
            let blob = repo.find_blob(entry.id())?;
            let (file, _) = open_regular(&workdir.join(gitmodules), MAX_GITMODULES_BYTES)?;
            ensure!(read_bounded(file, MAX_GITMODULES_BYTES)?.as_slice() == blob.content());
        }
        Err(error) if error.code() == git2::ErrorCode::NotFound => {
            ensure!(absent(&workdir.join(gitmodules)) && absent(&git.join("modules")));
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    for submodule in repo.submodules()? {
        let path = submodule.path();
        let name = Path::new(submodule.name().context("invalid module name")?);
        ensure!(safe_relative(path) && safe_relative(name));
        let checkout = workdir.join(path);
        let dot_git = checkout.join(".git");
        let expected = git.join("modules").join(name);
        if absent(&dot_git) && absent(&expected) {
            // Inactive submodules are skipped by Git, and have no local store.
            continue;
        }
        ensure!(modules.len() < MAX_STORES, "too many initialized modules");
        let pin = tree.get_path(path)?;
        ensure!(
            pin.filemode() == 0o160000,
            "submodule is not in the initial tree"
        );
        let pointer = link_path(&checkout, &dot_git, b"gitdir: ")?;
        let child = open_repo_at(&checkout)?;
        ensure!(
            checkout.canonicalize()? == checkout
                && pointer.canonicalize()? == expected
                && child.path().canonicalize()? == expected
                && child.commondir().canonicalize()? == expected
                && child.head()?.peel_to_commit()?.id() == pin.id(),
            "submodule checkout is not the expected initial store"
        );
        let mut module = Module {
            relative: expected.strip_prefix(admin)?.to_path_buf(),
            git: Identity::directory(&expected)?,
            objects: Identity::directory(&expected.join("objects"))?,
            tags: Vec::new(),
        };
        ensure!(
            module.matches(&expected)?,
            "submodule store is not exclusive"
        );
        for (index, reference) in child.references_glob("refs/tags/*")?.enumerate() {
            ensure!(index < MAX_TAGS_PER_STORE, "too many initial tags");
            let reference = reference?;
            let (Ok(name), Some(object)) = (reference.name(), reference.target()) else {
                continue;
            };
            // Tags of a tree/blob are not commit roots. Failure to resolve any
            // tag cannot make its target an exempt commit.
            if let Ok(commit) = reference.peel_to_commit() {
                module.tags.push(Tag {
                    name: name.to_owned(),
                    object: object.to_string(),
                    commit: commit.id().to_string(),
                });
            }
        }
        modules.push(module);
        collect_modules(&child, pin.id(), admin, &expected, depth + 1, modules)?;
    }
    Ok(())
}

/// Only unchanged refs from a proven initial import contribute negative tips.
/// No enumeration of live refs, subprocesses, or remote access in this lookup.
pub(super) fn upstream_tag_commits(git_dir: &Path) -> Vec<String> {
    applicable_commits(git_dir).unwrap_or_default()
}

fn applicable_commits(git_dir: &Path) -> Result<Vec<String>> {
    let dir = git_dir.canonicalize()?;
    let admin = dir
        .ancestors()
        .skip(1)
        .take(MAX_DEPTH * 3)
        .find(|path| {
            path.parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "worktrees")
                && path.join("commondir").is_file()
        })
        .context("not a linked-worktree submodule store")?;
    let (_, receipt) = receipt_at(admin)?;
    let (subject, _) = resolve_subject(admin, Oid::from_str(&receipt.subject.commit)?)?;
    ensure!(subject == receipt.subject);
    let relative = dir.strip_prefix(admin)?;
    let mut selected = None;
    for module in receipt
        .modules
        .iter()
        .filter(|module| relative.starts_with(&module.relative))
    {
        ensure!(
            module.matches(&admin.join(&module.relative))?,
            "submodule store replaced"
        );
        if module.relative == relative {
            selected = Some(module);
        }
    }
    let module = selected.context("no receipt for this store")?;
    ensure!(module.tags.len() <= MAX_TAGS_PER_STORE);
    match fs::symlink_metadata(dir.join("packed-refs")) {
        Ok(meta) => ensure!(meta.is_file() && meta.len() <= MAX_PACKED_REFS_BYTES),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let repo = Repository::open_bare(&dir)?;
    let mut commits = Vec::new();
    for tag in &module.tags {
        if !tag.name.starts_with("refs/tags/") {
            continue;
        }
        let object = Oid::from_str(&tag.object)?;
        // The direct object's identity binds its immutable peel; do not load
        // an arbitrary object chain from the live store during deletion.
        if repo
            .find_reference(&tag.name)
            .is_ok_and(|r| r.target() == Some(object))
        {
            Oid::from_str(&tag.commit)?;
            commits.push(tag.commit.clone());
        }
    }
    ensure!(module.matches(&dir)? && Identity::directory(admin)? == subject.admin);
    commits.sort_unstable();
    commits.dedup();
    Ok(commits)
}

pub(super) struct RemovalReceipt {
    admin: PathBuf,
    path: PathBuf,
}

/// Capture before removal while the exact linked-worktree registration exists.
pub(super) fn removal_receipt(admin: &Path) -> Option<RemovalReceipt> {
    let admin = admin.canonicalize().ok()?;
    let (path, _) = receipt_at(&admin).ok()?;
    Some(RemovalReceipt { admin, path })
}

impl RemovalReceipt {
    /// Called only by an authorized removal path after successful removal/prune.
    pub(super) fn retire_if_gone(self) {
        if absent(&self.admin) {
            if let Err(error) = fs::remove_file(&self.path) {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::debug!(target: "git.worktree", %error, "could not retire submodule provenance");
                }
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_APP_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn with_test_store<T>(app_dir: &Path, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_APP_DIR.replace(self.0.take());
        }
    }
    let _reset = Restore(TEST_APP_DIR.replace(Some(app_dir.to_path_buf())));
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_support::{commit, run_git};
    use crate::git::GitWorktree;
    use tempfile::TempDir;

    struct Remote {
        path: TempDir,
        tip: String,
        pin: String,
        extra: String,
    }

    impl Remote {
        fn new(nested: Option<&Self>) -> Self {
            let path = TempDir::new().unwrap();
            new_repo(path.path());
            if let Some(nested) = nested {
                record_submodule(path.path(), "inner", "nested", nested);
            }
            let repo = open_repo_at(path.path()).unwrap();
            let tip = repo.head().unwrap().target().unwrap();
            // Neither off-branch tag is an ancestor of the other or of main.
            let pin = commit(&repo, None, &[("pin", b"p")], &[tip], Some(50)).to_string();
            let extra = commit(&repo, None, &[("extra", b"e")], &[tip], Some(60)).to_string();
            run_git(path.path(), &["tag", "pin", &pin]);
            run_git(
                path.path(),
                &["tag", "-a", "extra", "-m", "upstream", &extra],
            );
            Self {
                path,
                tip: tip.to_string(),
                pin,
                extra,
            }
        }
    }

    fn new_repo(path: &Path) {
        run_git(path, &["init", "-q", "-b", "main"]);
        run_git(path, &["commit", "-qm", "init", "--allow-empty"]);
    }

    fn record_submodule(path: &Path, name: &str, checkout: &str, remote: &Remote) {
        let url = format!("file://{}", remote.path.path().display());
        for (key, value) in [("path", checkout), ("url", url.as_str())] {
            run_git(
                path,
                &[
                    "config",
                    "-f",
                    ".gitmodules",
                    &format!("submodule.{name}.{key}"),
                    value,
                ],
            );
        }
        // Use the outer module's tip in the recursive fixture so its initial
        // tree records the inner pin. The one-layer fixture uses the tag pin.
        let pin = if name == "outer" {
            &remote.tip
        } else {
            &remote.pin
        };
        run_git(path, &["add", ".gitmodules"]);
        run_git(
            path,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{pin},{checkout}"),
            ],
        );
        run_git(path, &["commit", "-qm", "record submodule"]);
    }

    fn worktree(root: &Path, remote: &Remote, nested: bool) -> (PathBuf, PathBuf, Initialization) {
        let main = root.join("main");
        let checkout = root.join("checkout");
        fs::create_dir(&main).unwrap();
        new_repo(&main);
        record_submodule(
            &main,
            if nested { "outer" } else { "leaf" },
            "vendor",
            remote,
        );
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "fixture",
                checkout.to_str().unwrap(),
            ],
        );
        let receipt = Initialization::begin(&main, &checkout).unwrap();
        (main, checkout, receipt)
    }

    fn initialize(checkout: &Path) {
        run_git(
            checkout,
            &[
                "-c",
                "protocol.file.allow=always",
                "-c",
                "init.templateDir=",
                "submodule",
                "update",
                "--init",
                "--recursive",
            ],
        );
    }

    #[test]
    fn initial_extra_tag_is_proven_but_later_packed_or_retargeted_tags_are_not() {
        let root = TempDir::new().unwrap();
        let app = TempDir::new().unwrap();
        let remote = Remote::new(None);
        let (_, checkout, receipt) = worktree(root.path(), &remote, false);
        let store = receipt.admin.join("modules/leaf");
        let module = checkout.join("vendor");
        with_test_store(app.path(), || {
            initialize(&checkout);
            assert_eq!(run_git(&module, &["rev-parse", "HEAD"]).trim(), remote.pin);
            assert_eq!(
                run_git(&module, &["branch", "-r", "--contains", &remote.extra]).trim(),
                ""
            );
            receipt.finish().unwrap();
            let mut initial = vec![remote.pin.clone(), remote.extra.clone()];
            initial.sort_unstable();
            assert_eq!(upstream_tag_commits(&store), initial);

            let repo = open_repo_at(&module).unwrap();
            let pin = Oid::from_str(&remote.pin).unwrap();
            let local = commit(&repo, None, &[("only-local", b"l")], &[pin], Some(70)).to_string();
            run_git(&module, &["tag", "local", &local]);
            run_git(&module, &["pack-refs", "--all"]);
            assert!(!store.join("refs/tags/local").exists());
            assert_eq!(
                run_git(&module, &["rev-parse", "refs/tags/local"]).trim(),
                local
            );
            assert_eq!(upstream_tag_commits(&store), initial);

            run_git(
                &module,
                &[
                    "tag",
                    "-fa",
                    "extra",
                    "-m",
                    "local annotation",
                    &remote.extra,
                ],
            );
            assert_eq!(
                run_git(&module, &["rev-parse", "extra^{commit}"]).trim(),
                remote.extra
            );
            assert_eq!(upstream_tag_commits(&store), vec![remote.pin]);
        });
    }

    #[test]
    fn nested_receipt_follows_relocation_but_rejects_replaced_parent_object_store() {
        let root = TempDir::new().unwrap();
        let app = TempDir::new().unwrap();
        let inner = Remote::new(None);
        let outer = Remote::new(Some(&inner));
        let (main, checkout, receipt) = worktree(root.path(), &outer, true);
        let outer_store = receipt.admin.join("modules/outer");
        let nested_store = outer_store.join("modules/inner");
        let git = GitWorktree::new(main).unwrap();
        let trash = root.path().join("trash").join("holding");
        fs::create_dir(trash.parent().unwrap()).unwrap();
        with_test_store(app.path(), || {
            initialize(&checkout);
            receipt.finish().unwrap();
            let mut initial = vec![inner.pin.clone(), inner.extra.clone()];
            initial.sort_unstable();
            assert_eq!(upstream_tag_commits(&nested_store), initial);
            git.move_worktree(&checkout, &trash).unwrap();
            assert_eq!(upstream_tag_commits(&nested_store), initial);
            git.move_worktree(&trash, &checkout).unwrap();
            assert_eq!(upstream_tag_commits(&nested_store), initial);

            let objects = outer_store.join("objects");
            let old = outer_store.join("old-objects");
            fs::rename(&objects, &old).unwrap();
            fs::create_dir(&objects).unwrap();
            for entry in fs::read_dir(old).unwrap() {
                let entry = entry.unwrap();
                fs::rename(entry.path(), objects.join(entry.file_name())).unwrap();
            }
            // The child still has its exact original tagged commit, but the
            // receipt cannot cross a replaced ancestor store.
            assert_eq!(
                run_git(
                    &checkout.join("vendor/nested"),
                    &["rev-parse", "extra^{commit}"]
                )
                .trim(),
                inner.extra
            );
            assert!(upstream_tag_commits(&nested_store).is_empty());
        });
    }

    #[test]
    fn unpublished_initialization_and_reused_store_have_no_receipt() {
        let root = TempDir::new().unwrap();
        let app = TempDir::new().unwrap();
        let remote = Remote::new(None);
        let (main, checkout, receipt) = worktree(root.path(), &remote, false);
        with_test_store(app.path(), || {
            let store = receipt.admin.join("modules/leaf");
            initialize(&checkout);
            drop(receipt); // No successful publication, e.g. a later nested clone failed.
            assert_eq!(
                run_git(&checkout.join("vendor"), &["rev-parse", "extra^{commit}"]).trim(),
                remote.extra
            );
            assert!(upstream_tag_commits(&store).is_empty());
            assert!(Initialization::begin(&main, &checkout).is_none());
        });
    }
}
