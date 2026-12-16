//! Session storage - JSON file persistence with in-process and cross-process
//! locking.
//!
//! `Storage` serialises read-modify-write cycles via two layers:
//!
//! 1. **In-process per-profile mutex** (one `Arc<Mutex<()>>` per profile name,
//!    registered process-wide). Performance + observability layer, not a
//!    correctness primitive on the supported platforms (Linux, macOS): a
//!    userspace mutex is roughly an order of magnitude cheaper than the
//!    flock syscall on the uncontended path, and same-thread re-entry
//!    deadlocks here immediately rather than via a 50ms polling loop on
//!    the flock. Removing this layer would still produce correct on-disk
//!    state because `fs2::FileExt` maps to `flock(2)`, whose locks are
//!    scoped to the open file description (OFD) on **both** Linux and
//!    macOS/BSD. (A common misconception is that macOS `flock` is
//!    process-scoped; it is not. Apple's flock(2) man page and
//!    `xnu/bsd/kern/kern_descrip.c::sys_flock` key the lock on
//!    `fp->fp_glob`, the open file description, identical in effect to
//!    Linux's documented OFD scoping.) Every `Storage::update` opens its
//!    own fd via `OpenOptions::open`, so two `Storage` handles in the
//!    same process get distinct OFDs and `flock` between them conflicts
//!    just as it does between processes. If AoE is ever ported to a
//!    platform whose underlying lock primitive is process-scoped (e.g.
//!    POSIX `fcntl(F_SETLK)` advisory locks, or certain Windows backends
//!    that key on the `HANDLE` rather than the open file description),
//!    this mutex becomes load-bearing and must not be removed without
//!    re-establishing intra-process exclusion.
//! 2. **Cross-process advisory `flock(2)`** on a sidecar lock file
//!    (`<profile_dir>/.storage.lock` for sessions+groups,
//!    `<app_dir>/.workspace-ordering.lock` for ordering). Sole guarantor
//!    of write serialisation; `atomic_write` separately guarantees that
//!    lock-free readers observe a consistent JSON document. Every mutator
//!    holds the flock from before `load` until after `atomic_write`.
//!    Polled `fs2::FileExt::try_lock_exclusive` with a 50ms backoff so
//!    that a wait longer than 1s fires a single `tracing::warn`; the
//!    kernel releases the lock on process exit, including SIGKILL, so a
//!    crashed peer cannot wedge other aoe processes. Mirrors the pattern
//!    already used by `recovery.rs` and `logging.rs`.
//!
//! Title writers additionally hold an app-global, per-session title flock
//! across persistence and the post-commit tmux rekey. It is independent of
//! profile so a cross-profile move and writers using either profile still
//! serialize. Terminal title writers and launch callers then acquire the
//! source profile's per-instance lifecycle flock before any profile Storage
//! mutex/flock: session title -> lifecycle -> Storage.
//!
//! Native whole-profile writers acquire the session-service reload gate after
//! operation locks, before the storage transition, and retain it through adoption.
//! Bound registry commits fsync the resolved parent after each atomic replacement.
//!
//! Identity-changing writers take app-global identity, optional session title,
//! then lifecycle and profile storage locks. `aoe add` has no lifecycle lock.
//! Hold identity through commit/publication; rekey retains title/lifecycle only.
//! Launch and same-profile restart omit identity; cross-profile restart does not.
//! Never acquire identity or title while holding lifecycle or profile storage.
//!
//! Purge, trash, restore and reconciliation serialize resource changes with identity.
//! Reacquire identity before lifecycle after hooks or asynchronous runtime teardown.
//! Catalogue transactions take identity before the store transition.
//!
//! Acquire the store transition before publication and profile-save mutexes.
//! Release it between launch phases before invoking a migration.
//!
//! Server callers MUST drop `AppState.instances` (tokio RwLock) before
//! acquiring any flock via `tokio::task::spawn_blocking`. A flock can park on
//! a wedged peer for arbitrary time; holding the tokio RwLock across the wait
//! would block every other reader/writer and park the worker thread. The
//! cross-process storage flock is acquired AFTER the in-process mutex and
//! released BEFORE it (RAII drop order). The closure passed to `update` is
//! `FnOnce(...) -> Result<R>` and cannot await, so `std::sync::Mutex` is safe
//! across the body even on the tokio runtime. A caller already holding the
//! outer session-title and lifecycle locks must use the internal locked launch
//! path rather than reacquiring them.
//!
//! `Storage::update` closures must remain CPU/memory only (no network, user
//! input, or tmux work). The profile-move transaction has one explicit
//! exception: its `before_commit` effect may perform an already-preflighted
//! worktree move or sandbox-container release, never a tmux rekey. Across that
//! effect BOTH per-profile mutexes and BOTH cross-process storage flocks are
//! held (they are acquired in canonical directory order before `load` and
//! released only after the final write), so every peer process is excluded from
//! both profiles. Every subprocess is bounded: Git mutations use the worktree
//! mutation timeout and container commands use the runtime timeout. The effect
//! must not re-enter storage.
//!
//! Residual window: `before_commit` can move the worktree before profile rows
//! are written. A later write or sync failure may retain source and target rows
//! with the same global session id, or retain only the source row pointing at
//! the old leaf. The TUI excludes ambiguous ids instead of selecting a profile
//! by iteration order. Effect-first ordering still makes a failed worktree move
//! a clean abort that changes no profile row.
//!
//! `update_workspace_ordering` and `Storage::update` must NOT be called from
//! inside each other's closures. They use distinct lock files but acquiring
//! both in different orders across processes would deadlock cross-process.
//! Today no caller does this; this comment is the invariant.

use anyhow::{anyhow, Context, Result};
use fs2::FileExt;
use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(test)]
static WRITE_FAILURES_FOR_TEST: std::sync::LazyLock<Mutex<HashMap<PathBuf, usize>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) struct WriteFailureGuard {
    path: PathBuf,
}

#[cfg(test)]
impl Drop for WriteFailureGuard {
    fn drop(&mut self) {
        let mut failures = WRITE_FAILURES_FOR_TEST
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = failures.get_mut(&self.path) {
            *count -= 1;
            if *count == 0 {
                failures.remove(&self.path);
            }
        }
    }
}

use crate::file_watch::FileWatchService;

use super::{
    get_app_dir, get_profile_dir, get_profile_dir_path, resolve_existing_profile, Group, Instance,
};

/// Sidecar lock file name for per-profile storage. Lives next to
/// `sessions.json` and `groups.json` and covers both: every code path that
/// mutates them does so as a pair under the same in-process mutex, so a
/// single sidecar is sufficient and avoids any sub-file lock-ordering rule.
pub(crate) const STORAGE_LOCK_FILENAME: &str = ".storage.lock";

/// Sidecar lock file name for the global workspace-ordering file. Lives in
/// `<app_dir>` next to `workspace-ordering.json`.
const WORKSPACE_LOCK_FILENAME: &str = ".workspace-ordering.lock";
/// Sidecar lock prefix for one session's launch lifecycle. The validated
/// instance id is appended verbatim, yielding one lock per (profile, instance).
const INSTANCE_LIFECYCLE_LOCK_PREFIX: &str = ".instance-lifecycle-";
/// Sidecar lock for every mutation that can create or change a session's
/// `(title, project_path)` identity. It lives at app scope because TUI renames
/// can move a row between profiles.
/// The historical filename is retained so mixed-version processes still
/// coordinate during an upgrade.
const SESSION_IDENTITY_LOCK_FILENAME: &str = ".title-mutation.lock";
/// Sidecar lock prefix for one session's title persistence plus tmux rekey.
/// Lives at the app-data root so it remains stable across profile moves.
const SESSION_TITLE_LOCK_PREFIX: &str = ".session-title-";

/// Emit a tracing warn if the cross-process `flock` is held by a peer for
/// longer than this. Surfaces a wedged peer in `aoe logs` instead of a
/// silent stall. The acquire itself blocks indefinitely; the warning is
/// observability only, not a timeout.
const FLOCK_WAIT_WARN_AFTER: Duration = Duration::from_secs(1);

/// Write `content` atomically (temp file + data/metadata fsync + rename + best-effort dir fsync).
/// Existing perms are preserved; on a fresh file the result is tempfile's 0o600 default.
/// All fallible file mutations complete before the final rename, so an error
/// means the destination was not replaced.
///
/// A symlink at `path` is resolved first and the write lands on the target, so
/// a user who symlinks `config.toml` (or any other file we own) into a dotfiles
/// repo keeps the link: `rename(2)` would otherwise replace it with a regular
/// file and silently desync the dotfile tree (#2784, #3186). Nothing in AoE
/// wants to clobber such a link, so this is the single write behavior rather
/// than an opt-in helper the next caller can forget to reach for.
pub(crate) fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    let resolved = resolve_symlink_chain(path)?;
    atomic_write_resolved(&resolved, content)
}

fn atomic_write_resolved(path: &Path, content: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or_else(|| {
        anyhow!(
            "atomic_write needs a path with a parent: {}",
            path.display()
        )
    })?;
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(content)?;
    if let Some(perms) = existing_perms {
        tmp.as_file().set_permissions(perms)?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    // Best-effort dir fsync so the rename itself survives power loss.
    if let Ok(dir_file) = fs::File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

/// Replace `root`/`rel` with `content`, creating `rel`'s directories, without
/// ever traversing a symlink below `root`.
///
/// For the files AoE writes inside a bind mount the container can write to. A
/// process in the sandbox can plant a link at the destination, or swap a
/// parent directory for one, between the create and the write; a plain
/// `std::fs::write` follows either and lands on a host file of the container's
/// choosing. Every component below `root` is opened `O_NOFOLLOW` from the
/// previous directory's descriptor, so a swapped ancestor fails the walk
/// instead of redirecting it, and the temp file is created and renamed through
/// that descriptor rather than by path. `root` itself is the caller's trusted
/// anchor (an AoE-owned directory, or the host side of the mount, which the
/// container cannot replace) and is opened normally.
///
/// [`atomic_write`] is the opposite contract, resolving symlinks so a user's
/// dotfile link survives, and must not be used for these paths.
///
/// The temp name is unique per attempt, so two concurrent installs cannot
/// rename each other's half-written file, and the result is 0o644: the reader
/// is a process in the container, which need not be the uid owning the bind.
#[cfg(unix)]
pub(crate) fn replace_file_no_follow(root: &Path, rel: &Path, content: &[u8]) -> Result<()> {
    replace_file_no_follow_as(
        root,
        rel,
        content,
        nix::sys::stat::Mode::from_bits_truncate(0o644),
    )
}

/// Windows has no `O_NOFOLLOW` walk here; the sandbox this guards against is
/// Linux and macOS only. Kept so the module compiles.
#[cfg(not(unix))]
pub(crate) fn replace_file_no_follow(root: &Path, rel: &Path, content: &[u8]) -> Result<()> {
    let path = root.join(rel);
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("replace_file_no_follow needs a path with a parent"))?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(content)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path)?;
    Ok(())
}

/// [`replace_file_no_follow`] with an explicit mode, for content that must not
/// stay world readable.
#[cfg(unix)]
pub(crate) fn replace_file_no_follow_as(
    root: &Path,
    rel: &Path,
    content: &[u8],
    mode: nix::sys::stat::Mode,
) -> Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::{open, openat, OFlag};
    use nix::sys::stat::{mkdirat, Mode};
    use std::os::fd::OwnedFd;

    let (dirs, file_name) = split_no_follow_rel(rel, "replace_file_no_follow")?;

    let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    // The anchor is created the ordinary way; anything that could plant a
    // symlink above it already owns the tree AoE writes into.
    fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let mut dir: OwnedFd = open(root, dir_flags, Mode::empty())
        .with_context(|| format!("opening {}", root.display()))?;
    for name in dirs {
        match mkdirat(&dir, name, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => {
                return Err(anyhow!(e)).with_context(|| {
                    format!("creating {} under {}", rel.display(), root.display())
                })
            }
        }
        dir = openat(&dir, name, dir_flags | OFlag::O_NOFOLLOW, Mode::empty()).with_context(
            || {
                format!(
                    "opening {:?} under {}: a symlink there would redirect the write",
                    name,
                    root.display()
                )
            },
        )?;
    }

    replace_anchored_file(&dir, file_name, content, mode)
        .with_context(|| format!("writing {} under {}", rel.display(), root.display()))
}

pub(crate) fn replace_anchored_file(
    dir: &std::os::fd::OwnedFd,
    file_name: &std::ffi::OsStr,
    content: &[u8],
    mode: nix::sys::stat::Mode,
) -> Result<()> {
    use nix::fcntl::{openat, renameat, OFlag};
    use nix::sys::stat::fchmod;
    use nix::unistd::{unlinkat, UnlinkatFlags};
    let tmp_name = format!(
        ".{}.{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id(),
        NO_FOLLOW_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let tmp = openat(
        dir,
        tmp_name.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
        mode,
    )?;

    let written = (|| -> Result<()> {
        let mut file = fs::File::from(tmp);
        file.write_all(content)?;
        fchmod(&file, mode)?;
        file.sync_all()?;
        drop(file);
        renameat(dir, tmp_name.as_str(), dir, file_name)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = unlinkat(dir, tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    written
}

/// Split `rel` into the directories to walk and the final name, rejecting
/// anything but plain relative components so no `..` or absolute segment can
/// leave the anchor. `what` names the caller for the error.
fn split_no_follow_rel<'a>(
    rel: &'a Path,
    what: &str,
) -> Result<(Vec<&'a std::ffi::OsStr>, &'a std::ffi::OsStr)> {
    let mut dirs = Vec::new();
    let mut file_name = None;
    let mut components = rel.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(anyhow!(
                "{what} needs a plain relative path, got {}",
                rel.display()
            ));
        };
        if components.peek().is_some() {
            dirs.push(name);
        } else {
            file_name = Some(name);
        }
    }
    let file_name = file_name.ok_or_else(|| anyhow!("{what} needs a file name"))?;
    Ok((dirs, file_name))
}

/// Read `root`/`rel` as UTF-8 without ever traversing a symlink below `root`.
///
/// The read half of [`replace_file_no_follow`]'s contract, for the same
/// bind-mounted files. Validating the pathname and then reopening it to read
/// leaves a window a process sharing the bind wins by swapping the file for a
/// symlink, which pulls a host file into the config AoE merges and republishes
/// into the container. Here every component is opened `O_NOFOLLOW` from the
/// previous descriptor, and the decisive regular-file check and the bytes both
/// come from that one descriptor, so there is no pathname to re-resolve.
///
/// `None` when the entry is missing, is not a regular file (a planted link
/// included), or cannot be read: callers merge into what they read, so absent
/// is the fail-closed answer.
#[cfg(unix)]
pub(crate) fn read_file_no_follow(root: &Path, rel: &Path) -> Result<Option<String>> {
    Ok(read_file_no_follow_impl(root, rel, || {})?.and_then(|bytes| String::from_utf8(bytes).ok()))
}

/// [`read_file_no_follow`] without the UTF-8 decode, for callers that verify a
/// file's bytes rather than parse them.
#[cfg(unix)]
pub(crate) fn read_file_no_follow_bytes(root: &Path, rel: &Path) -> Result<Option<Vec<u8>>> {
    read_file_no_follow_impl(root, rel, || {})
}

/// Delete `root`/`rel` when it is a regular file whose bytes satisfy `matches`.
///
/// The unlink runs through the parent-directory descriptor the no-follow walk
/// opened, and the entry's identity is checked again right before it, so a link
/// or a swap below `root` neither redirects the deletion nor removes a different
/// file. `false` when the entry is missing, is not a regular file, or its bytes
/// no longer satisfy `matches`.
#[cfg(unix)]
pub(crate) fn remove_file_no_follow_if(
    root: &Path,
    rel: &Path,
    matches: impl Fn(&[u8]) -> bool,
) -> Result<bool> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::fstatat;
    use nix::unistd::{unlinkat, UnlinkatFlags};

    let Some(entry) = open_no_follow(root, rel, || {})? else {
        return Ok(false);
    };
    if !matches(&entry.bytes) {
        return Ok(false);
    }
    let Ok(current) = fstatat(
        &entry.dir,
        entry.name.as_os_str(),
        AtFlags::AT_SYMLINK_NOFOLLOW,
    ) else {
        return Ok(false);
    };
    if current.st_dev != entry.device || current.st_ino != entry.inode {
        return Ok(false);
    }
    unlinkat(
        &entry.dir,
        entry.name.as_os_str(),
        UnlinkatFlags::NoRemoveDir,
    )
    .with_context(|| format!("removing {} under {}", rel.display(), root.display()))?;
    Ok(true)
}

/// `after_inspect` runs once the final entry has been classified, before it is opened.
#[cfg(unix)]
fn read_file_no_follow_impl(
    root: &Path,
    rel: &Path,
    after_inspect: impl FnOnce(),
) -> Result<Option<Vec<u8>>> {
    open_no_follow(root, rel, after_inspect).map(|entry| entry.map(|entry| entry.bytes))
}

/// A regular file read through the no-follow walk, with the descriptor of the
/// directory that holds it.
#[cfg(unix)]
struct AnchoredEntry {
    dir: std::os::fd::OwnedFd,
    name: std::ffi::OsString,
    bytes: Vec<u8>,
    device: libc::dev_t,
    inode: libc::ino_t,
}

#[cfg(unix)]
fn open_no_follow(
    root: &Path,
    rel: &Path,
    after_inspect: impl FnOnce(),
) -> Result<Option<AnchoredEntry>> {
    use nix::fcntl::{open, openat, OFlag};
    use nix::sys::stat::{fstat, Mode};
    use std::io::Read;

    let (dirs, file_name) = split_no_follow_rel(rel, "read_file_no_follow")?;

    let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let Ok(mut dir) = open(root, dir_flags, Mode::empty()) else {
        return Ok(None);
    };
    for name in dirs {
        let Ok(next) = openat(&dir, name, dir_flags | OFlag::O_NOFOLLOW, Mode::empty()) else {
            return Ok(None);
        };
        dir = next;
    }

    let regular = |mode| mode & libc::S_IFMT == libc::S_IFREG;

    // `O_PATH` pins the entry without invoking a FIFO or device open, so a swap after
    // this point cannot redirect the read.
    #[cfg(target_os = "linux")]
    let (before, mut file) = {
        let pinned = openat(
            &dir,
            file_name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        );
        let Ok(pinned) = pinned else {
            return Ok(None);
        };
        let Ok(before) = fstat(&pinned) else {
            return Ok(None);
        };
        if !regular(before.st_mode) {
            return Ok(None);
        }
        after_inspect();
        // No `O_NOFOLLOW`: the proc entry is a magic link to the pinned object.
        let proc_path = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&pinned));
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
        let Ok(fd) = open(proc_path.as_str(), flags, Mode::empty()) else {
            return Ok(None);
        };
        (before, fs::File::from(fd))
    };

    // No `O_PATH` here, so a swap between the stat and the open can still open a
    // special file; the `fstat` below only rejects it afterwards.
    #[cfg(not(target_os = "linux"))]
    let (before, mut file) = {
        use nix::fcntl::AtFlags;
        use nix::sys::stat::fstatat;
        let Ok(before) = fstatat(&dir, file_name, AtFlags::AT_SYMLINK_NOFOLLOW) else {
            return Ok(None);
        };
        if !regular(before.st_mode) {
            return Ok(None);
        }
        after_inspect();
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
        let Ok(fd) = openat(&dir, file_name, flags, Mode::empty()) else {
            return Ok(None);
        };
        (before, fs::File::from(fd))
    };

    let Ok(after) = fstat(&file) else {
        return Ok(None);
    };
    if !regular(after.st_mode) || after.st_dev != before.st_dev || after.st_ino != before.st_ino {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Ok(None);
    }
    Ok(Some(AnchoredEntry {
        dir,
        name: file_name.to_os_string(),
        bytes,
        device: after.st_dev,
        inode: after.st_ino,
    }))
}

/// Windows keeps the check-then-open the unix arm closes; the sandbox this guards against
/// is Linux and macOS only.
#[cfg(not(unix))]
pub(crate) fn read_file_no_follow(root: &Path, rel: &Path) -> Result<Option<String>> {
    Ok(read_file_no_follow_bytes(root, rel)?.and_then(|bytes| String::from_utf8(bytes).ok()))
}

#[cfg(not(unix))]
pub(crate) fn read_file_no_follow_bytes(root: &Path, rel: &Path) -> Result<Option<Vec<u8>>> {
    split_no_follow_rel(rel, "read_file_no_follow")?;
    let path = root.join(rel);
    Ok(fs::symlink_metadata(&path)
        .is_ok_and(|metadata| metadata.is_file())
        .then(|| fs::read(&path).ok())
        .flatten())
}

#[cfg(not(unix))]
pub(crate) fn remove_file_no_follow_if(
    root: &Path,
    rel: &Path,
    matches: impl Fn(&[u8]) -> bool,
) -> Result<bool> {
    split_no_follow_rel(rel, "remove_file_no_follow_if")?;
    let path = root.join(rel);
    if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        return Ok(false);
    }
    let Ok(bytes) = fs::read(&path) else {
        return Ok(false);
    };
    if !matches(&bytes) {
        return Ok(false);
    }
    fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    Ok(true)
}

/// Serial for the per-attempt temp name in [`replace_file_no_follow`], so two
/// writers in one process cannot pick the same one inside a clock tick.
#[cfg(unix)]
static NO_FOLLOW_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Longest symlink chain followed when resolving a config file.
pub(crate) const MAX_SYMLINK_HOPS: usize = 32;

/// Resolve `path` through a symlink chain to the underlying target file. Used
/// for user-facing config files where users symlink to a dotfiles repo:
/// `rename(2)` would otherwise replace the symlink instead of updating the
/// target, silently desyncing the dotfile tree.
///
/// Returns `path` unchanged when it is not a symlink. When the chain ends in
/// a missing target (fresh install or dangling link), returns that target
/// path so the caller materialises a regular file there. Caps recursion at
/// 32 hops, well below typical kernel MAXSYMLINKS limits (40 on Linux, 32 on
/// Darwin); deeper chains are almost certainly loops.
pub(crate) fn resolve_symlink_chain(path: &Path) -> Result<PathBuf> {
    let mut current = path.to_path_buf();
    let mut hops: usize = 0;
    loop {
        match fs::symlink_metadata(&current) {
            Ok(metadata) if !metadata.file_type().is_symlink() => return Ok(current),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to inspect {}", current.display()));
            }
            Ok(_) => {}
        }

        if hops >= MAX_SYMLINK_HOPS {
            return Err(anyhow!("Symlink chain too deep: {}", path.display()));
        }

        let target = fs::read_link(&current)
            .with_context(|| format!("Failed to read symlink {}", current.display()))?;
        current = if target.is_absolute() {
            target
        } else {
            current
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(target)
        };
        hops += 1;
    }
}

/// Serialized read-modify-write of a small standalone data file.
pub(crate) fn locked_update<T, R, E>(
    path: &Path,
    parse: impl FnOnce(&str) -> Result<T>,
    serialize: impl Fn(&T) -> Result<String>,
    mutate: impl FnOnce(&mut T) -> std::result::Result<R, E>,
) -> Result<std::result::Result<R, E>>
where
    T: Default,
{
    let path = &resolve_symlink_chain(path)?;
    let dir = path.parent().ok_or_else(|| {
        anyhow!(
            "locked_update needs a path with a parent: {}",
            path.display()
        )
    })?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("locked_update needs a file path: {}", path.display()))?;
    let lock_name = format!(".{}.lock", file_name.to_string_lossy());
    let _flock = acquire_storage_flock(dir, &lock_name)?;

    let mut value = match fs::read_to_string(path) {
        Ok(content) if content.trim().is_empty() => T::default(),
        Ok(content) => parse(&content)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => T::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };

    let result = mutate(&mut value);
    if result.is_ok() {
        let content = serialize(&value)?;
        atomic_write(path, content.as_bytes())?;
        // Best-effort here, unlike atomic_write's "every fallible mutation before the
        // rename" contract.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
    Ok(result)
}

/// Missing or blank registries are empty; unreadable and nonregular paths are errors.
fn read_nonempty(path: &Path) -> Result<Option<String>> {
    open_regular_registry(path)?
        .map(read_registry_file)
        .transpose()
        .map(Option::flatten)
}

fn open_regular_registry(path: &Path) -> Result<Option<fs::File>> {
    let file = match crate::process::open_read_nonblocking(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(file) => file,
    };
    if !file.metadata()?.is_file() {
        anyhow::bail!("{} is not a regular file", path.display());
    }
    Ok(Some(file))
}

fn read_registry_file(mut file: fs::File) -> Result<Option<String>> {
    use std::io::Read;
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    if content.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(content))
}

/// A resolved data file protected by its sidecar flock.
/// The sidecar survives atomic replacement; aliases lock the same target.
pub(crate) struct LockedDataFile {
    target: super::anchored_fs::ResolvedDataFile,
    _flock: StorageFlock,
}

impl LockedDataFile {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::lock(super::anchored_fs::ResolvedDataFile::open(path)?)
    }

    pub(crate) fn lock(target: super::anchored_fs::ResolvedDataFile) -> Result<Self> {
        let (file, path) = target.open_sidecar()?;
        let flock = acquire_open_storage_flock(file, &path)?;
        Ok(Self {
            target,
            _flock: flock,
        })
    }

    pub(crate) fn read(&self) -> Result<Option<String>> {
        self.target.read()
    }
    pub(crate) fn read_recovery_bytes(&self) -> Result<Option<Vec<u8>>> {
        self.target.read_recovery_bytes()
    }

    pub(crate) fn quarantine_recovery_bytes(&self, bytes: &[u8]) -> Result<PathBuf> {
        self.target.quarantine_recovery_bytes(bytes)
    }

    pub(crate) fn lock_recovery(target: super::anchored_fs::ResolvedDataFile) -> Result<Self> {
        let (file, path) = target.open_sidecar()?;
        crate::process::validate_recovery_file(&file)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self {
                target,
                _flock: StorageFlock { file },
            }),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                anyhow::bail!("Recovery journal exclusion {} is busy; no authority was changed; retry after its owner finishes", path.display())
            }
            Err(error) => Err(error).with_context(|| {
                format!("Acquiring recovery journal exclusion {}", path.display())
            }),
        }
    }

    pub(crate) fn restrict_to_owner(&self) -> Result<()> {
        self.target.restrict_to_owner()
    }

    pub(crate) fn require_writable_existing(&self) -> Result<()> {
        self.target.require_writable_existing()
    }

    /// Publish through the locked, anchored slot and durably sync its actual parent.
    pub(crate) fn replace_and_sync(&self, content: &[u8]) -> Result<()> {
        self.target.replace(content)?;
        self.target.sync_parent()
    }

    pub(crate) fn into_target(self) -> super::anchored_fs::ResolvedDataFile {
        self.target
    }

    /// Return the closure result and complete committed value, without rereading.
    /// Missing/blank files start at T::default(). A mutator error writes nothing;
    /// the outer Result carries read, parse, serialization and write failures.
    pub(crate) fn update<T, R, E>(
        &self,
        parse: impl FnOnce(&str) -> Result<T>,
        serialize: impl Fn(&T) -> Result<String>,
        mutate: impl FnOnce(&mut T) -> std::result::Result<R, E>,
    ) -> Result<std::result::Result<(R, T), E>>
    where
        T: Default,
    {
        let mut value = match self.read()? {
            Some(content) if !content.trim().is_empty() => parse(&content)?,
            _ => T::default(),
        };
        let before = serialize(&value)?;
        let result = mutate(&mut value);
        if result.is_ok() {
            let content = serialize(&value)?;
            if content != before {
                self.target.replace(content.as_bytes())?;
            }
        }
        Ok(result.map(|result| (result, value)))
    }
}

/// Process-wide registry of per-profile save mutexes. Every `Storage::new` for
/// a given profile name resolves to the same `Arc<Mutex<()>>`, so independent
/// `Storage` handles in different parts of the process serialise correctly.
fn save_lock_for(profile: &str) -> Arc<Mutex<()>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let registry = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .entry(profile.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Dedicated lock for the global `workspace-ordering.json` file. Separate from
/// the per-profile registry because the file lives at the app-data root and is
/// shared across profiles.
fn workspace_ordering_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// RAII guard for a held cross-process `flock`. Drops via `fs2::FileExt::unlock`,
/// which is also performed by the kernel when the file descriptor is closed,
/// so a panic during the critical section still releases the lock.
pub(crate) struct StorageFlock {
    file: fs::File,
}

impl Drop for StorageFlock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

pub(crate) struct StorageTransition {
    flock: StorageFlock,
}

impl StorageTransition {
    pub(crate) fn acquire() -> Result<Self> {
        let (file, path) = open_existing_storage_lock_file(
            &super::get_app_dir()?,
            crate::migrations::v027_isolate_sandbox_stores::LOCK,
        )?;
        Ok(Self {
            flock: acquire_open_storage_shared_flock(file, &path)?,
        })
    }

    pub(crate) fn acquire_exclusive(app_dir: &Path) -> Result<Self> {
        Ok(Self {
            flock: acquire_storage_flock(
                app_dir,
                crate::migrations::v027_isolate_sandbox_stores::LOCK,
            )?,
        })
    }

    pub(crate) fn update_with_snapshot<F, R>(
        &self,
        storage: &Storage,
        f: F,
    ) -> Result<(R, Vec<Instance>, Vec<Group>)>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        self.verify_storage(storage)?;
        storage.update_snapshot_under_transition(f)
    }

    pub(crate) fn move_instances_with_effect_snapshot<F, B>(
        &self,
        source: &Storage,
        target: &Storage,
        changes: &[(Instance, Instance)],
        profile: ProfileMovePlan<'_>,
        validate_target: F,
        before_commit: B,
    ) -> Result<ProfileMoveCommit>
    where
        F: FnOnce(&[Instance], &mut [Instance]) -> Result<()>,
        B: FnOnce(&[Instance]) -> Result<()>,
    {
        source.move_instances_to_inner(
            target,
            changes,
            MoveTransactionPlan {
                profile,
                transition: Some(self),
            },
            validate_target,
            before_commit,
            sync_resolved_parent_directory,
        )
    }

    fn verify_storage(&self, storage: &Storage) -> Result<()> {
        let profile_dir = storage
            .sessions_path
            .parent()
            .context("sessions path needs a parent")?;
        let path = app_dir_for_profile_dir(profile_dir)
            .join(crate::migrations::v027_isolate_sandbox_stores::LOCK);
        anyhow::ensure!(
            same_filesystem_identity(&self.flock.file.metadata()?, &fs::metadata(path)?),
            "storage transition belongs to a different namespace"
        );
        Ok(())
    }
}

pub(super) fn app_dir_for_profile_dir(profile_dir: &Path) -> &Path {
    profile_dir
        .parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
        .and_then(Path::parent)
        .unwrap_or(profile_dir)
}

fn acquire_transition_flocks_for_profile_dirs(profile_dirs: &[&Path]) -> Result<Vec<StorageFlock>> {
    let mut app_dirs: Vec<PathBuf> = profile_dirs
        .iter()
        .map(|dir| app_dir_for_profile_dir(dir).to_path_buf())
        .collect();
    app_dirs.sort();
    app_dirs.dedup();
    app_dirs
        .iter()
        .map(|dir| {
            acquire_storage_shared_flock(dir, crate::migrations::v027_isolate_sandbox_stores::LOCK)
        })
        .collect()
}

#[cfg(unix)]
fn same_filesystem_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_filesystem_identity(_left: &fs::Metadata, _right: &fs::Metadata) -> bool {
    // Non-Unix alias checks use paths; reparse points lack portable stable identity.
    false
}

fn paths_share_filesystem_identity(left: &Path, right: &Path) -> Result<bool> {
    Ok(same_filesystem_identity(
        &fs::metadata(left)?,
        &fs::metadata(right)?,
    ))
}

fn existing_paths_share_filesystem_identity(left: &Path, right: &Path) -> Result<bool> {
    let left = resolve_symlink_chain(left)?;
    let right = resolve_symlink_chain(right)?;
    match (fs::metadata(&left), fs::metadata(&right)) {
        (Ok(left), Ok(right)) => Ok(same_filesystem_identity(&left, &right)),
        (Err(error), _) | (_, Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(false)
        }
        (Err(error), _) | (_, Err(error)) => Err(error.into()),
    }
}

fn open_storage_lock_file(dir: &Path, name: &str) -> Result<(fs::File, PathBuf)> {
    fs::create_dir_all(dir)?;
    open_existing_storage_lock_file(dir, name)
}

fn open_existing_storage_lock_file(dir: &Path, name: &str) -> Result<(fs::File, PathBuf)> {
    let path = dir.join(name);
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?
    };
    #[cfg(not(unix))]
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    Ok((file, path))
}
#[cfg(test)]
thread_local! {
    static LOCK_CONTENTION_OBSERVER: std::cell::RefCell<Option<std::sync::mpsc::Sender<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn observe_lock_contention_for_test(
    sender: std::sync::mpsc::Sender<PathBuf>,
) -> impl Drop {
    struct Observer(std::marker::PhantomData<std::rc::Rc<()>>);
    impl Drop for Observer {
        fn drop(&mut self) {
            LOCK_CONTENTION_OBSERVER.with(|slot| slot.borrow_mut().take());
        }
    }
    LOCK_CONTENTION_OBSERVER.with(|slot| {
        assert!(slot.borrow_mut().replace(sender).is_none());
    });
    Observer(std::marker::PhantomData)
}

#[cfg(test)]
fn report_lock_contention_for_test(path: &Path) {
    LOCK_CONTENTION_OBSERVER.with(|slot| {
        if let Some(sender) = slot.borrow_mut().take() {
            let _ = sender.send(path.to_path_buf());
        }
    });
}

pub(crate) fn acquire_open_storage_flock(file: fs::File, path: &Path) -> Result<StorageFlock> {
    if let Err(e) = file.try_lock_exclusive() {
        if e.kind() != std::io::ErrorKind::WouldBlock {
            return Err(e.into());
        }
        #[cfg(debug_assertions)]
        if let Some(marker) = std::env::var_os("AOE_E2E_STORAGE_LOCK_CONTENDED") {
            fs::write(marker, path.as_os_str().as_encoded_bytes())?;
        }
        #[cfg(test)]
        report_lock_contention_for_test(path);
        let started = Instant::now();
        let mut warned = false;
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => {
                    let waited = started.elapsed();
                    if waited >= FLOCK_WAIT_WARN_AFTER {
                        if warned {
                            tracing::info!(
                                target: "session.store",
                                ?waited,
                                path = %path.display(),
                                "storage flock acquired after wait"
                            );
                        } else {
                            tracing::warn!(
                                target: "session.store",
                                ?waited,
                                path = %path.display(),
                                "storage flock contended for >1s; another aoe process held it"
                            );
                        }
                    }
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if !warned && started.elapsed() >= FLOCK_WAIT_WARN_AFTER {
                        tracing::warn!(
                            target: "session.store",
                            path = %path.display(),
                            "storage flock contended for >1s; another aoe process is mid-write"
                        );
                        warned = true;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(StorageFlock { file })
}
fn acquire_open_storage_shared_flock(file: fs::File, path: &Path) -> Result<StorageFlock> {
    if let Err(e) = FileExt::try_lock_shared(&file) {
        if e.kind() != std::io::ErrorKind::WouldBlock {
            return Err(e.into());
        }
        #[cfg(test)]
        report_lock_contention_for_test(path);
        let started = Instant::now();
        let mut warned = false;
        loop {
            match FileExt::try_lock_shared(&file) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if !warned && started.elapsed() >= FLOCK_WAIT_WARN_AFTER {
                        tracing::warn!(
                            target: "session.store",
                            path = %path.display(),
                            "shared storage flock contended for >1s; another writer holds it"
                        );
                        warned = true;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(StorageFlock { file })
}

/// Acquire the app-wide session identity-mutation lock.
///
/// Callers must take this before loading authoritative profile storage and
/// retain it through duplicate validation, external rename effects, durable
/// writes, and any in-memory cache publication. See the module lock order.
///
/// Held across slow external effects. The tied worktree rename path
/// (`session::worktree_edit::edit_worktree_workdir`) may run `git branch -m`
/// and `git worktree move` while this lock is held. Both mutations are bounded
/// by `WORKTREE_MUTATION_TIMEOUT`, so a stalled filesystem returns an error
/// instead of blocking every identity writer indefinitely. Title writers
/// release this lock after the durable commit and retain their per-session
/// title and lifecycle locks through the bounded tmux rekey.
///
/// Imports, restores, and other creation surfaces that do not use guarded add
/// or rename paths remain outside this lock. The lock prevents participating
/// writers from introducing a duplicate; it does not repair existing rows.
pub(crate) fn acquire_session_identity_lock() -> Result<StorageFlock> {
    acquire_storage_flock(&get_app_dir()?, SESSION_IDENTITY_LOCK_FILENAME)
}

pub(crate) fn try_acquire_session_identity_lock() -> Result<Option<StorageFlock>> {
    try_acquire_storage_flock(&get_app_dir()?, SESSION_IDENTITY_LOCK_FILENAME)
}

pub(crate) fn acquire_migration_lifecycle_lock(
    profile_dir: &Path,
    instance_id: &str,
) -> Result<StorageFlock> {
    super::validate_instance_id(instance_id)?;
    acquire_recovery_storage_flock(
        profile_dir,
        &format!("{INSTANCE_LIFECYCLE_LOCK_PREFIX}{instance_id}.lock"),
    )
}

pub(crate) fn acquire_recovery_storage_flock(dir: &Path, name: &str) -> Result<StorageFlock> {
    let directory = super::AnchoredDir::open(dir)?;
    let (file, path) = directory.open_lock(name.as_ref())?;
    crate::process::validate_recovery_file(&file)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(StorageFlock { file }),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            anyhow::bail!("Recovery exclusion {} is busy; no authority was changed; retry after its owner finishes", path.display())
        }
        Err(error) => {
            Err(error).with_context(|| format!("Acquiring recovery exclusion {}", path.display()))
        }
    }
}

pub(crate) fn acquire_recovery_identity_lock() -> Result<StorageFlock> {
    acquire_recovery_storage_flock(&get_app_dir()?, SESSION_IDENTITY_LOCK_FILENAME)
}

/// Serialize one session's title commit and post-commit tmux rekey across
/// profiles and processes.
/// Callers must acquire this app-dir lock before a source per-instance
/// lifecycle flock and before any profile [`Storage`] lock, then hold it until
/// rekeying finishes. Keeping it separate from lifecycle locks limits its
/// scope to title writers while still covering cross-profile moves.
pub(crate) fn acquire_session_title_lock(instance_id: &str) -> Result<StorageFlock> {
    super::validate_instance_id(instance_id)
        .context("refusing session title lock for invalid instance id")?;
    acquire_storage_flock(
        &get_app_dir()?,
        &format!("{SESSION_TITLE_LOCK_PREFIX}{instance_id}.lock"),
    )
}
pub(crate) struct TerminalHandoffDriver {
    session_id: String,
    _flock: StorageFlock,
}

impl TerminalHandoffDriver {
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }
}

pub(crate) fn try_acquire_terminal_handoff_driver(
    instance_id: &str,
) -> Result<Option<TerminalHandoffDriver>> {
    super::validate_instance_id(instance_id)
        .context("refusing handoff driver lock for invalid instance id")?;
    Ok(try_acquire_storage_flock(
        &get_app_dir()?,
        &format!(".terminal-handoff-{instance_id}.lock"),
    )?
    .map(|flock| TerminalHandoffDriver {
        session_id: instance_id.to_owned(),
        _flock: flock,
    }))
}

// Thread-local crash injection isolates concurrent transaction tests.
#[cfg(test)]
thread_local! {
    static TEST_CRASH_POINTS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn arm_test_crash_point(name: &str) {
    TEST_CRASH_POINTS.with(|points| points.borrow_mut().push(name.to_string()));
}

#[cfg(test)]
fn test_crash_point(name: &str) {
    let armed = TEST_CRASH_POINTS.with(|points| points.borrow().iter().any(|armed| armed == name));
    if armed {
        panic!("simulated crash at crash point `{name}`");
    }
}

#[cfg(test)]
pub(crate) fn disarm_test_crash_points() {
    TEST_CRASH_POINTS.with(|points| points.borrow_mut().clear());
}

/// RAII wrapper so a failing assertion between arm and disarm can never leave
/// an armed point panicking an unrelated test scheduled on the same thread.
#[cfg(test)]
pub(crate) struct ArmedCrashPoint;

#[cfg(test)]
impl ArmedCrashPoint {
    pub(crate) fn arm(name: &'static str) -> Self {
        arm_test_crash_point(name);
        Self
    }
}

#[cfg(test)]
impl Drop for ArmedCrashPoint {
    fn drop(&mut self) {
        disarm_test_crash_points();
    }
}

pub(crate) fn sync_parent_directory(path: &Path) -> Result<()> {
    let resolved = resolve_symlink_chain(path)?;
    sync_resolved_parent_directory(&resolved)
}

#[cfg(unix)]
fn sync_resolved_parent_directory(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("path has no parent: {}", path.display()))?;
    fs::File::open(parent)
        .with_context(|| format!("opening profile directory {}", parent.display()))?
        .sync_all()
        .with_context(|| format!("syncing profile directory {}", parent.display()))
}

#[cfg(not(unix))]
fn sync_resolved_parent_directory(path: &Path) -> Result<()> {
    path.parent()
        .ok_or_else(|| anyhow!("path has no parent: {}", path.display()))?;
    // Rust exposes no portable directory flush outside Unix.
    Ok(())
}

pub(crate) fn atomic_write_verified(path: &Path, content: &[u8]) -> Result<()> {
    atomic_write_verified_resolved(path, content).map(|_| ())
}

fn restore_file_durably<W, S>(
    path: &Path,
    content: &[u8],
    write_context: W,
    sync_context: S,
) -> Result<()>
where
    W: FnOnce() -> String,
    S: FnOnce() -> String,
{
    atomic_write_verified(path, content).with_context(write_context)?;
    sync_parent_directory(path).with_context(sync_context)
}

fn atomic_write_verified_resolved(path: &Path, content: &[u8]) -> Result<PathBuf> {
    let resolved = resolve_symlink_chain(path)?;
    if let Err(error) = atomic_write_resolved(&resolved, content) {
        if fs::read(&resolved).is_ok_and(|persisted| persisted == content) {
            tracing::warn!(
                target: "session.store",
                error = %error,
                path = %resolved.display(),
                "profile move write committed but reported an error"
            );
            return Ok(resolved);
        }
        return Err(error);
    }
    Ok(resolved)
}

/// Acquire the cross-process advisory `flock` on `<dir>/<name>` by polling
/// `try_lock_exclusive` every 50ms until it is granted. Open semantics
/// mirror `recovery::try_acquire_recovery_lock` (read+write, create, no
/// truncate) and `logging.rs`'s rotation lock.
///
/// Polling instead of `lock_exclusive` is deliberate: `fs2` exposes no hook
/// to instrument a blocking acquire, and we need a single `tracing::warn`
/// after `FLOCK_WAIT_WARN_AFTER` so a wedged peer is observable in
/// `aoe logs`. The 50ms cadence is below human perception and far above any
/// realistic mutator's hold time.
///
/// On Unix the lock file is chmodded to `0o600` so it never widens beyond
/// the rest of `<app_dir>` regardless of the caller's umask. The kernel
/// releases the lock on process exit (including SIGKILL), so a crashed peer
/// cannot wedge us forever.
pub(crate) fn acquire_storage_flock(dir: &Path, name: &str) -> Result<StorageFlock> {
    let (file, path) = open_storage_lock_file(dir, name)?;
    acquire_open_storage_flock(file, &path)
}

pub(crate) fn acquire_storage_shared_flock(dir: &Path, name: &str) -> Result<StorageFlock> {
    let (file, path) = open_storage_lock_file(dir, name)?;
    acquire_open_storage_shared_flock(file, &path)
}

/// [`acquire_storage_flock`] without the wait: `None` when another holder has
/// the lock, for a caller that must not block while it holds a lock ordered
/// before this one.
pub(crate) fn try_acquire_storage_flock(dir: &Path, name: &str) -> Result<Option<StorageFlock>> {
    let (file, _) = open_storage_lock_file(dir, name)?;
    try_acquire_open_storage_flock(file)
}

fn try_acquire_open_storage_flock(file: fs::File) -> Result<Option<StorageFlock>> {
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(StorageFlock { file })),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Cached disk rows; callers apply live status only to the returned clones.
#[derive(Default)]
pub(crate) struct SessionsFileCache {
    entry: Option<(super::anchored_fs::DataFileStamp, bool, Vec<Instance>)>,
    first_seen: Option<(super::anchored_fs::DataFileStamp, std::time::Instant)>,
    #[cfg(test)]
    reads: usize,
    #[cfg(test)]
    clock: Option<std::time::Instant>,
    #[cfg(test)]
    around_read: Option<Box<dyn FnMut(bool) + Send>>,
}

impl SessionsFileCache {
    /// Covers two-second filesystem timestamps.
    const TIMESTAMP_TICK: std::time::Duration = std::time::Duration::from_secs(2);

    fn now(&self) -> std::time::Instant {
        #[cfg(test)]
        if let Some(now) = self.clock {
            return now;
        }
        std::time::Instant::now()
    }
}

pub struct Storage {
    profile: String,
    sessions_path: PathBuf,
    files: Option<Box<ProfileFiles>>,
    save_lock: Arc<Mutex<()>>,
    /// Dispatch successful in-process writes to file-watch subscribers.
    file_watch: Arc<FileWatchService>,
}

/// A channel-local binding to the profile and the current sessions-file name.
pub(crate) struct NativeInputStore {
    storage: Storage,
    lifecycle_leaf: std::ffi::OsString,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeInputRevision {
    profile_identity: (u64, u64),
    sessions: super::anchored_fs::DataFileStamp,
}

impl NativeInputStore {
    pub(crate) fn profile(&self) -> &str {
        self.storage.profile()
    }

    pub(crate) fn acquire_lifecycle_lock(&self) -> Result<StorageFlock> {
        let files = self
            .storage
            .files
            .as_deref()
            .context("unbound input store")?;
        let (file, _) = files.directory.open_lock(&self.lifecycle_leaf)?;
        // Never queue a keystroke behind another process's lifecycle mutation.
        try_acquire_open_storage_flock(file)?.context("terminal lifecycle is busy")
    }

    /// Inspect the current directory entry, never a retained data-file descriptor.
    pub(crate) fn revision(&self) -> Result<NativeInputRevision> {
        self.storage.verify_bound_profile()?;
        let files = self
            .storage
            .files
            .as_deref()
            .context("unbound input store")?;
        let sessions = files
            .sessions
            .stamp()?
            .context("native input sessions file is missing")?;
        Ok(NativeInputRevision {
            profile_identity: self.storage.bound_profile_identity()?,
            sessions,
        })
    }

    pub(crate) fn load_complete(&self) -> Result<(NativeInputRevision, Vec<Instance>)> {
        let files = self
            .storage
            .files
            .as_deref()
            .context("unbound input store")?;
        let (file, _) = files
            .directory
            .open_lock(std::ffi::OsStr::new(STORAGE_LOCK_FILENAME))?;
        FileExt::try_lock_shared(&file).context("terminal storage read lock unavailable")?;
        let _flock = StorageFlock { file };
        let revision = self.revision()?;
        let rows = self.storage.load_instances_complete()?;
        anyhow::ensure!(
            revision == self.revision()?,
            "native input sessions revision changed while reading"
        );
        Ok((revision, rows))
    }
}

pub(crate) type SessionMutation<'a> =
    dyn FnMut(&mut Vec<Instance>, &mut Vec<Group>) -> Result<()> + 'a;

#[derive(Debug, thiserror::Error)]
#[error("runtime state is unavailable")]
pub(crate) struct NativeStoreUnavailable;

/// The durable write succeeded; only canonical adoption failed.
#[derive(Debug, thiserror::Error)]
#[error("session metadata was committed but canonical adoption failed")]
pub(crate) struct SessionCommitApplied;

#[derive(Debug, Clone)]
pub(crate) enum LifecycleRelease {
    Reservation(super::LifecycleOperation),
    IndeterminateLaunch(super::LaunchFinalizationPending),
    RefusedLaunch(super::Status),
}

#[derive(Debug, thiserror::Error)]
#[error("Refused launch is pending durable reservation release")]
pub(crate) struct RefusedLaunchRelease {
    pub(crate) generation: u64,
    pub(crate) status: super::Status,
}

impl LifecycleRelease {
    pub(crate) fn retries(&self) -> bool {
        !matches!(self, Self::Reservation(_))
    }

    pub(crate) fn probe_birth(&self) -> Result<bool> {
        match self {
            Self::Reservation(_) | Self::RefusedLaunch(_) => Ok(false),
            Self::IndeterminateLaunch(pending) => pending.probe_birth(),
        }
    }

    pub(crate) fn apply(&self, row: &mut Instance, generation: u64, birth_proven: bool) {
        match self {
            Self::Reservation(operation) => {
                row.release_lifecycle_reservation_if_owned(*operation, generation);
            }
            Self::IndeterminateLaunch(pending) => pending.apply(row, birth_proven),
            Self::RefusedLaunch(status) => {
                row.finish_lifecycle_status(super::LifecycleOperation::Launch, generation, *status);
            }
        }
    }
}

const LOCAL_DEFERRED_RELEASE_ATTEMPTS: usize = 7;

pub(super) fn retry_deferred_lifecycle_release(
    retry: bool,
    mut attempt: impl FnMut() -> Result<()>,
    mut wait: impl FnMut(std::time::Duration),
) -> Result<()> {
    let attempts = if retry {
        LOCAL_DEFERRED_RELEASE_ATTEMPTS
    } else {
        1
    };
    let mut delay = std::time::Duration::from_secs(1);
    for index in 0..attempts {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(error) if index + 1 == attempts => return Err(error),
            Err(_) => {
                wait(delay);
                delay = (delay * 2).min(std::time::Duration::from_secs(60));
            }
        }
    }
    unreachable!("the deferred release always attempts at least once")
}

pub(crate) trait SessionStore: Send + Sync {
    fn storage(&self) -> &Storage;
    fn load(&self) -> Result<Vec<Instance>>;
    fn check_available(&self) -> Result<()>;
    fn configuration(&self, profile: Option<&str>) -> Result<super::config::Config>;
    fn sandbox_configuration(
        &self,
        base: &super::config::SandboxConfig,
        project: &Path,
    ) -> Result<Option<super::config::SandboxConfig>> {
        self.check_available()?;
        super::config::repo_config::resolve_sandbox_config_with_repo(base, project)
    }
    /// Runs synchronously, at most once and exactly once on success.
    /// Mutation errors must prevent the write.
    fn commit(&self, mutation: &mut SessionMutation<'_>) -> Result<()>;
    /// Finalize initial readiness without replacing newer runtime activity.
    fn commit_launch_ready(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
        self.commit(mutation)
    }
    /// Commit fields other than status: the live row keeps the status it shows.
    fn commit_metadata(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
        self.commit(mutation)
    }
    fn release_lifecycle_reservation(
        &self,
        id: &str,
        release: LifecycleRelease,
        generation: u64,
        lifecycle: Option<StorageFlock>,
    ) -> Result<()> {
        self.check_available()?;
        if matches!(release, LifecycleRelease::IndeterminateLaunch(_))
            && !self.load()?.iter().any(|row| {
                row.id == id
                    && row.lifecycle_reservation_is_owned(
                        super::LifecycleOperation::Launch,
                        generation,
                    )
            })
        {
            return Ok(());
        }
        let birth_proven = release.probe_birth()?;
        let _lifecycle = match lifecycle {
            Some(lifecycle) => lifecycle,
            None => self.storage().acquire_instance_lifecycle_lock(id)?,
        };
        self.commit(&mut |rows, _| {
            if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                release.apply(row, generation, birth_proven);
            }
            Ok(())
        })
    }
    fn defer_lifecycle_release(
        self,
        id: String,
        release: LifecycleRelease,
        generation: u64,
        lifecycle: Option<StorageFlock>,
    ) where
        Self: Sized + 'static,
    {
        let session = id.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("aoe-lifecycle-reservation-release".into())
            .spawn(move || {
                let retry = release.retries();
                let mut lifecycle = lifecycle;
                if let Err(error) = retry_deferred_lifecycle_release(
                    retry,
                    || {
                        self.release_lifecycle_reservation(
                            &id,
                            release.clone(),
                            generation,
                            lifecycle.take(),
                        )
                    },
                    std::thread::sleep,
                ) {
                    tracing::warn!(target: "session.lifecycle", session = %id, %error, "deferred reservation release failed");
                }
            })
        {
            tracing::error!(target: "session.lifecycle", session = %session, %error, "could not spawn reservation-release thread");
        }
    }
    fn managed_capture_store_is_exclusive(
        &self,
        current: &Instance,
        backend: crate::agents::SessionCaptureBackend,
        current_store: &Path,
    ) -> Result<bool>;
    fn sandbox_registry_guard(&self) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
        None
    }
    fn commit_sandbox_checkpoint(
        &self,
        checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<'_>,
    ) -> Result<()>;
    fn migrate_sandbox_store(
        &self,
        id: &str,
        runtime: &crate::containers::ContainerRuntime,
    ) -> Result<()>;
}

/// Repository overrides stay separate from trusted host hook settings.
pub(crate) struct LaunchConfig {
    pub global: super::config::Config,
    pub profile: super::config::Config,
    sandbox: Option<super::config::SandboxConfig>,
}

impl LaunchConfig {
    pub(crate) fn sandbox(&self) -> &super::config::SandboxConfig {
        self.sandbox.as_ref().unwrap_or(&self.profile.sandbox)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CaptureStorage<'a> {
    Profiles(&'a Arc<FileWatchService>),
    Scoped(&'a dyn SessionStore),
    Provided(&'a dyn Fn(&str) -> Result<&'a dyn SessionStore>),
}

impl CaptureStorage<'_> {
    pub(crate) fn launch_configuration(
        &self,
        profile: &str,
        project: &Path,
    ) -> Result<LaunchConfig> {
        match self {
            Self::Profiles(_) => Ok(local_launch_configuration(profile, project)),
            Self::Scoped(_) | Self::Provided(_) => {
                self.with_store(profile, |storage| storage.launch_configuration(project))
            }
        }
    }

    pub(crate) fn with_store<R>(
        &self,
        profile: &str,
        action: impl FnOnce(&dyn SessionStore) -> Result<R>,
    ) -> Result<R> {
        let storage = match self {
            Self::Profiles(file_watch) => {
                let storage = Storage::new(profile, (*file_watch).clone())?;
                return action(&storage);
            }
            Self::Scoped(storage) => *storage,
            Self::Provided(provider) => provider(profile)?,
        };
        anyhow::ensure!(
            storage.storage().profile() == profile,
            "capture profile changed during launch"
        );
        action(storage)
    }
}

impl dyn SessionStore + '_ {
    pub(crate) fn launch_configuration(&self, project: &Path) -> Result<LaunchConfig> {
        let global = self.configuration(None)?;
        let profile = self.configuration(Some(self.storage().profile()))?;
        let sandbox = self.sandbox_configuration(&profile.sandbox, project)?;
        Ok(LaunchConfig {
            global,
            profile,
            sandbox,
        })
    }

    pub(crate) fn update<F, R>(&self, mutation: F) -> Result<R>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        let mut mutation = Some(mutation);
        let mut result = None;
        self.commit(&mut |rows, groups| {
            let mutation = mutation.take().context("session mutation invoked twice")?;
            result = Some(mutation(rows, groups)?);
            Ok(())
        })?;
        result.context("session commit did not invoke its mutation")
    }
}

fn local_configuration(profile: Option<&str>) -> super::config::Config {
    let mut config = match profile {
        Some(profile) => super::config::profile_config::resolve_config_or_warn(profile),
        None => super::config::Config::load_or_warn(),
    };
    super::config::profile_config::apply_cityhall_overrides(&mut config);
    config
}

fn local_sandbox_configuration(
    base: &super::config::SandboxConfig,
    project: &Path,
) -> Option<super::config::SandboxConfig> {
    match super::config::repo_config::resolve_sandbox_config_with_repo(base, project) {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(target: "session.store",
                "Failed to load repo sandbox config at {}, falling back to profile config: {error:#}",
                project.display());
            None
        }
    }
}

pub(super) fn local_launch_configuration(profile: &str, project: &Path) -> LaunchConfig {
    let global = local_configuration(None);
    let profile = local_configuration(Some(profile));
    let sandbox = local_sandbox_configuration(&profile.sandbox, project);
    LaunchConfig {
        global,
        profile,
        sandbox,
    }
}

impl SessionStore for Storage {
    fn storage(&self) -> &Storage {
        self
    }

    fn load(&self) -> Result<Vec<Instance>> {
        Storage::load(self)
    }

    fn check_available(&self) -> Result<()> {
        match self.files.as_deref() {
            Some(files) => files.verify_current(&self.sessions_path),
            None => {
                ProfileFiles::open(&self.sessions_path, ProfileRootPolicy::Canonical).map(|_| ())
            }
        }
    }

    fn configuration(&self, profile: Option<&str>) -> Result<super::config::Config> {
        Ok(local_configuration(profile))
    }

    fn sandbox_configuration(
        &self,
        base: &super::config::SandboxConfig,
        project: &Path,
    ) -> Result<Option<super::config::SandboxConfig>> {
        Ok(local_sandbox_configuration(base, project))
    }

    fn commit(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
        self.update(mutation)
    }

    fn commit_sandbox_checkpoint(
        &self,
        checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<'_>,
    ) -> Result<()> {
        checkpoint.commit_local()
    }

    fn migrate_sandbox_store(
        &self,
        id: &str,
        runtime: &crate::containers::ContainerRuntime,
    ) -> Result<()> {
        crate::migrations::migrate_sandbox_store_for_with(
            id,
            Some(crate::migrations::progress::tracing_reporter()),
            self,
            runtime,
        )
    }

    fn managed_capture_store_is_exclusive(
        &self,
        current: &Instance,
        backend: crate::agents::SessionCaptureBackend,
        current_store: &Path,
    ) -> Result<bool> {
        if !current.is_sandboxed() {
            return Ok(false);
        }
        let check = || -> Result<bool> {
            let current_store = std::fs::canonicalize(current_store)?;
            let home = dirs::home_dir().context("home directory unavailable")?;
            let mut profiles = super::list_profiles()?;
            if !profiles.iter().any(|profile| profile == self.profile()) {
                profiles.push(self.profile().to_owned());
            }
            for profile in profiles {
                let peers = if profile == self.profile() {
                    self.load()?
                } else {
                    Storage::new_unwatched(&profile)?.load()?
                };
                let mut config = None;
                for peer in peers {
                    if !peer.is_managed_capture_peer(&current.id, profile == self.profile()) {
                        continue;
                    }
                    let config = config.get_or_insert_with(|| {
                        super::config::profile_config::resolve_config_or_warn(&profile)
                    });
                    if peer.managed_capture_store_conflicts(backend, &current_store, config, &home)
                    {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        };
        Ok(check().unwrap_or(false))
    }
}

#[derive(Clone, Copy)]
enum ProfileRootPolicy {
    Canonical,
    Reference,
}

struct ProfileFiles {
    policy: ProfileRootPolicy,
    directory: super::anchored_fs::AnchoredDir,
    sessions: super::anchored_fs::ResolvedDataFile,
    groups: super::anchored_fs::ResolvedDataFile,
}

impl ProfileFiles {
    fn open(path: &Path, policy: ProfileRootPolicy) -> Result<Self> {
        let root = path.parent().context("sessions path needs a parent")?;
        let directory = match policy {
            ProfileRootPolicy::Canonical => super::anchored_fs::AnchoredDir::open(root)?,
            ProfileRootPolicy::Reference => super::anchored_fs::AnchoredDir::open_reference(root)?,
        };
        let sessions =
            directory.resolve_file(path.file_name().context("sessions path needs a leaf")?)?;
        let groups = directory.resolve_file(std::ffi::OsStr::new("groups.json"))?;
        Ok(Self {
            policy,
            directory,
            sessions,
            groups,
        })
    }

    fn verify_current(&self, path: &Path) -> Result<()> {
        let current = Self::open(path, self.policy)?;
        if !self.directory.same_directory(&current.directory)?
            || !self.sessions.same_target(&current.sessions)?
            || !self.groups.same_target(&current.groups)?
        {
            anyhow::bail!("profile storage binding changed");
        }
        Ok(())
    }
}

/// The Custom sort every Client shares (#1169, #5896). `order` holds workspace ids
/// (`repoPath::branch`, or `repoPath::__session__::id` for a session without a worktree);
/// `repositories` holds repository paths for the Repository headers. Both are partial:
/// entries never moved sit on top, newest first. Global, not per profile, because the
/// sidebar shows every profile at once.
#[derive(serde::Deserialize, serde::Serialize, Default)]
pub struct WorkspaceOrdering {
    pub order: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ProfileMoveRejected(&'static str);

#[derive(Debug)]
pub(crate) struct ProfileMoveCommit {
    pub(crate) source: (Vec<Instance>, Vec<Group>),
    pub(crate) target: (Vec<Instance>, Vec<Group>),
}

struct MoveDataFile<'a> {
    path: &'a Path,
    bound: Option<&'a super::anchored_fs::ResolvedDataFile>,
}

impl MoveDataFile<'_> {
    fn write(&self, content: &[u8]) -> Result<Option<PathBuf>> {
        match self.bound {
            Some(file) => file.replace_preserving_permissions(content).map(|()| None),
            None => atomic_write_verified_resolved(self.path, content).map(Some),
        }
    }

    fn sync_parent(&self) -> Result<()> {
        match self.bound {
            Some(file) => file.sync_parent(),
            None => sync_parent_directory(self.path),
        }
    }

    fn sync_target(
        &self,
        resolved: Option<&Path>,
        sync: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<()> {
        match self.bound {
            Some(file) => file.sync_parent(),
            None => sync(resolved.context("profile move target has no resolved path")?),
        }
    }

    fn restore<W, S>(&self, content: &[u8], write_context: W, sync_context: S) -> Result<()>
    where
        W: FnOnce() -> String,
        S: FnOnce() -> String,
    {
        if self.bound.is_none() {
            return restore_file_durably(self.path, content, write_context, sync_context);
        }
        let _ = self.write(content).with_context(write_context)?;
        self.sync_parent().with_context(sync_context)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GroupMovePlan {
    source_path: String,
    target_path: String,
    move_subtree: bool,
}

impl GroupMovePlan {
    pub(crate) fn single(source_path: &str, target_path: &str) -> Self {
        Self {
            source_path: source_path.to_string(),
            target_path: target_path.to_string(),
            move_subtree: false,
        }
    }

    pub(crate) fn subtree(source_path: &str, target_path: &str) -> Self {
        Self {
            source_path: source_path.to_string(),
            target_path: target_path.to_string(),
            move_subtree: true,
        }
    }
}

pub(crate) struct ProfileMovePlan<'a> {
    pub(crate) group_move: &'a GroupMovePlan,
    pub(crate) merge_complete_post: bool,
    /// Preserve the conversation for an account-only tool swap.
    pub(crate) account_swap: bool,
}

struct MoveTransactionPlan<'a> {
    profile: ProfileMovePlan<'a>,
    transition: Option<&'a StorageTransition>,
}

fn apply_group_move(
    plan: &GroupMovePlan,
    source_instances: &[Instance],
    source_groups: &mut Vec<Group>,
    target_instances: &[Instance],
    target_groups: &mut Vec<Group>,
) {
    let source_prefix = format!("{}/", plan.source_path);
    let matches_source = |path: &str| {
        !plan.source_path.is_empty()
            && (path == plan.source_path || (plan.move_subtree && path.starts_with(&source_prefix)))
    };
    let transfer_source_metadata = plan.move_subtree || plan.source_path == plan.target_path;
    let moving_groups: Vec<Group> = source_groups
        .iter()
        .filter(|group| transfer_source_metadata && matches_source(&group.path))
        .cloned()
        .collect();

    if !plan.target_path.is_empty() {
        for mut group in moving_groups {
            let path = if group.path == plan.source_path {
                plan.target_path.clone()
            } else {
                format!(
                    "{}{}",
                    plan.target_path,
                    &group.path[plan.source_path.len()..]
                )
            };
            if target_groups.iter().any(|existing| existing.path == path) {
                continue;
            }
            group.name = path.rsplit('/').next().unwrap_or(&path).to_string();
            group.path = path;
            group.children.clear();
            target_groups.push(group);
        }
    }

    if plan.move_subtree {
        source_groups.retain(|group| !matches_source(&group.path));
    } else if !plan.source_path.is_empty() {
        let source_still_uses_path = source_instances.iter().any(|instance| {
            instance.group_path == plan.source_path
                || instance.group_path.starts_with(&source_prefix)
        });
        let has_explicit_descendant = source_groups
            .iter()
            .any(|group| group.path.starts_with(&source_prefix));
        if !source_still_uses_path && !has_explicit_descendant {
            source_groups.retain(|group| group.path != plan.source_path);
        }
    }

    // Preserve insertion order so unchanged group JSON is not rewritten.
    *source_groups =
        super::GroupTree::new_with_groups(source_instances, source_groups).get_all_groups();
    *target_groups =
        super::GroupTree::new_with_groups(target_instances, target_groups).get_all_groups();
}

#[derive(Clone, Copy)]
enum ReadPolicy<'a> {
    /// Quarantines corrupt rows and fails if they cannot be preserved, so a write never
    /// replaces the store without a copy.
    Recover,
    /// `Recover` for plain reads: a quarantine failure is logged and the healthy rows returned.
    RecoverRead,
    ReadOnly,
    Complete(&'a ProfileFiles),
}

impl Storage {
    pub fn new(profile: &str, file_watch: Arc<FileWatchService>) -> Result<Self> {
        let profile_name = if profile.is_empty() {
            super::config::resolve_default_profile()
        } else {
            profile.to_string()
        };

        let profile_dir = get_profile_dir(&profile_name)?;
        let sessions_path = profile_dir.join("sessions.json");
        let save_lock = save_lock_for(&profile_name);

        Ok(Self {
            profile: profile_name,
            files: None,
            sessions_path,
            save_lock,
            file_watch,
        })
    }

    /// [`Storage::new`] without file-watch subscriptions.
    pub fn new_unwatched(profile: &str) -> Result<Self> {
        Self::new(profile, FileWatchService::noop())
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_path(profile: &str, sessions_path: PathBuf) -> Self {
        Self {
            profile: profile.to_string(),
            files: None,
            sessions_path,
            save_lock: save_lock_for(profile),
            file_watch: FileWatchService::noop(),
        }
    }

    /// Bind an existing profile and its data files without creating directories.
    pub fn open(profile: &str, file_watch: Arc<FileWatchService>) -> Result<Self> {
        Self::open_bound(profile, file_watch, ProfileRootPolicy::Canonical)
    }

    /// Read an admitted profile reference, including an account-switcher alias.
    pub fn open_reference(profile: &str) -> Result<Self> {
        Self::open_bound(
            profile,
            FileWatchService::noop(),
            ProfileRootPolicy::Reference,
        )
    }

    /// Read a catalog-admitted component without interpreting it as a profile selector.
    pub(crate) fn open_inventory_reference(
        profile: &str,
        file_watch: Arc<FileWatchService>,
    ) -> Result<Self> {
        let mut components = Path::new(profile).components();
        anyhow::ensure!(
            matches!(
                components.next(),
                Some(std::path::Component::Normal(component))
                    if component == std::ffi::OsStr::new(profile)
            ) && components.next().is_none(),
            "Invalid admitted profile component"
        );
        Self::open_resolved_profile(profile.to_owned(), file_watch, ProfileRootPolicy::Reference)
    }

    fn open_bound(
        profile: &str,
        file_watch: Arc<FileWatchService>,
        policy: ProfileRootPolicy,
    ) -> Result<Self> {
        let profile_name = resolve_existing_profile(profile)?;
        Self::open_resolved_profile(profile_name, file_watch, policy)
    }

    fn open_resolved_profile(
        profile_name: String,
        file_watch: Arc<FileWatchService>,
        policy: ProfileRootPolicy,
    ) -> Result<Self> {
        let profile_dir = get_profile_dir_path(&profile_name)?;
        let sessions_path = profile_dir.join("sessions.json");
        let save_lock = save_lock_for(&profile_name);

        Ok(Self {
            profile: profile_name,
            files: Some(Box::new(ProfileFiles::open(&sessions_path, policy)?)),
            sessions_path,
            save_lock,
            file_watch,
        })
    }

    /// [`Storage::open`] without file-watch subscriptions.
    pub fn open_unwatched(profile: &str) -> Result<Self> {
        Self::open(profile, FileWatchService::noop())
    }

    pub(crate) fn bind_native_input(self, instance_id: &str) -> Result<NativeInputStore> {
        super::validate_instance_id(instance_id)?;
        self.verify_bound_profile()?;
        Ok(NativeInputStore {
            storage: self,
            lifecycle_leaf: format!("{INSTANCE_LIFECYCLE_LOCK_PREFIX}{instance_id}.lock").into(),
        })
    }

    /// Serialize launch/restart and explicit resume-target mutation for one
    /// instance across every process using this profile.
    ///
    /// This lock is deliberately distinct from `.storage.lock`: lifecycle
    /// callers hold it while invoking `Storage::update`, so reusing the storage
    /// flock would deadlock. Every lifecycle caller acquires this lock first,
    /// then takes short-lived storage flocks as needed.
    pub(crate) fn acquire_instance_lifecycle_lock(
        &self,
        instance_id: &str,
    ) -> Result<StorageFlock> {
        super::validate_instance_id(instance_id)
            .context("refusing lifecycle lock for invalid instance id")?;
        if let Some(files) = &self.files {
            let name = format!("{INSTANCE_LIFECYCLE_LOCK_PREFIX}{instance_id}.lock");
            let (file, path) = files.directory.open_lock(std::ffi::OsStr::new(&name))?;
            return acquire_open_storage_flock(file, &path);
        }
        let profile_dir = self
            .sessions_path
            .parent()
            .ok_or_else(|| anyhow!("sessions path has no profile directory"))?;
        acquire_storage_flock(
            profile_dir,
            &format!("{INSTANCE_LIFECYCLE_LOCK_PREFIX}{instance_id}.lock"),
        )
    }

    /// [`Self::acquire_instance_lifecycle_lock`] without the wait; `None` while another holder has it.
    pub(crate) fn try_acquire_instance_lifecycle_lock(
        &self,
        instance_id: &str,
    ) -> Result<Option<StorageFlock>> {
        super::validate_instance_id(instance_id)
            .context("refusing lifecycle lock for invalid instance id")?;
        let name = format!("{INSTANCE_LIFECYCLE_LOCK_PREFIX}{instance_id}.lock");
        if let Some(files) = &self.files {
            let (file, _) = files.directory.open_lock(std::ffi::OsStr::new(&name))?;
            return try_acquire_open_storage_flock(file);
        }
        let profile_dir = self
            .sessions_path
            .parent()
            .ok_or_else(|| anyhow!("sessions path has no profile directory"))?;
        try_acquire_storage_flock(profile_dir, &name)
    }

    #[cfg(test)]
    pub(crate) fn save_locks_are_free_for_test(&self) -> bool {
        let profile_dir = self.sessions_path.parent().expect("profile directory");
        self.save_lock.try_lock().is_ok()
            && try_acquire_storage_flock(profile_dir, STORAGE_LOCK_FILENAME)
                .expect("probe storage lock")
                .is_some()
    }

    /// Whether some holder currently has `instance_id`'s lifecycle lock.
    #[cfg(test)]
    pub(crate) fn instance_lifecycle_lock_is_held_for_test(&self, instance_id: &str) -> bool {
        let profile_dir = self.sessions_path.parent().expect("profile directory");
        try_acquire_storage_flock(
            profile_dir,
            &format!("{INSTANCE_LIFECYCLE_LOCK_PREFIX}{instance_id}.lock"),
        )
        .expect("probe lifecycle lock")
        .is_none()
    }

    /// Fail writes through any handle for this sessions path until the guard drops.
    #[cfg(test)]
    pub(crate) fn fail_writes_for_test(&self) -> crate::session::storage::WriteFailureGuard {
        let path = self.sessions_path.clone();
        *WRITE_FAILURES_FOR_TEST
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(path.clone())
            .or_default() += 1;
        crate::session::storage::WriteFailureGuard { path }
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// Absolute path of this profile's `sessions.json`. Recovery and the
    /// duplicate-detection surface report it so users can act on exact files.
    pub(crate) fn sessions_path(&self) -> &Path {
        &self.sessions_path
    }

    pub(crate) fn cleanup_protection(
        &self,
        current: &Instance,
    ) -> Result<super::path_identity::CleanupProtection> {
        self.cleanup_protection_inner(std::slice::from_ref(current), false)
    }

    pub(crate) fn cleanup_protection_excluding(
        &self,
        excluded: &[Instance],
    ) -> Result<super::path_identity::CleanupProtection> {
        self.cleanup_protection_inner(excluded, true)
    }

    fn resolve_registry(path: &Path) -> Result<super::anchored_fs::ResolvedDataFile> {
        let parent = path
            .parent()
            .context("registry directory missing")?
            .canonicalize()?;
        super::anchored_fs::ResolvedDataFile::open(
            &parent.join(path.file_name().context("registry file name missing")?),
        )
    }

    pub(crate) fn checkout_claimed_elsewhere(
        selected: &Path,
        id: &str,
        checkout: &Path,
        include_descendants: bool,
    ) -> Result<bool> {
        let profile_dir = selected.parent().context("profile directory missing")?;
        let paths =
            super::sandbox_store_reclaim::registry_paths(app_dir_for_profile_dir(profile_dir))?;
        let selected = Self::resolve_registry(selected)?;
        let mut selected_seen = false;
        let mut seen: Vec<super::anchored_fs::ResolvedDataFile> = Vec::new();
        for path in paths {
            let bound = Self::resolve_registry(&path)?;
            let is_selected = bound.same_target(&selected)?;
            selected_seen |= is_selected;
            let mut duplicate = false;
            for prior in &seen {
                duplicate |= prior.same_target(&bound)?;
            }
            if duplicate {
                continue;
            }
            let content = bound
                .read()?
                .with_context(|| format!("Registry disappeared: {}", path.display()))?;
            for row in serde_json::from_str::<Vec<Instance>>(&content)? {
                if is_selected && row.id == id {
                    continue;
                }
                let paths = std::iter::once(row.project_path)
                    .chain(row.pre_trash_project_path)
                    .chain(row.workspace_info.into_iter().flat_map(|workspace| {
                        std::iter::once(workspace.workspace_dir)
                            .chain(workspace.repos.into_iter().map(|repo| repo.worktree_path))
                    }));
                for claim in paths {
                    match Path::new(&claim).canonicalize() {
                        Ok(path)
                            if path == checkout
                                || (include_descendants && path.starts_with(checkout)) =>
                        {
                            return Ok(true)
                        }
                        Ok(_) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            ) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            seen.push(bound);
        }
        anyhow::ensure!(selected_seen, "Selected session registry is unavailable");
        Ok(false)
    }

    fn cleanup_protection_inner(
        &self,
        excluded: &[Instance],
        require_match: bool,
    ) -> Result<super::path_identity::CleanupProtection> {
        let exclusions = excluded
            .iter()
            .map(|row| {
                let path = if row.source_profile.is_empty() {
                    self.sessions_path.clone()
                } else {
                    super::get_profile_dir_path(&row.source_profile)?.join("sessions.json")
                };
                Ok((
                    Self::resolve_registry(&path)?,
                    row.id.as_str(),
                    row.lifecycle_generation,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut matched = require_match.then(|| vec![false; exclusions.len()]);
        let profile_dir = self
            .sessions_path
            .parent()
            .context("profile directory missing")?;
        let paths =
            super::sandbox_store_reclaim::registry_paths(app_dir_for_profile_dir(profile_dir))?;
        let selected = Self::resolve_registry(&self.sessions_path)?;
        let mut selected_seen = false;
        let mut seen: Vec<super::anchored_fs::ResolvedDataFile> = Vec::new();
        let mut protection = super::path_identity::CleanupProtection::default();
        for path in paths {
            let bound = Self::resolve_registry(&path)?;
            selected_seen |= bound.same_target(&selected)?;
            let mut duplicate = false;
            for prior in &seen {
                duplicate |= prior.same_target(&bound)?;
            }
            if duplicate {
                continue;
            }
            let content = bound
                .read()?
                .with_context(|| format!("Registry disappeared: {}", path.display()))?;
            let rows: Vec<Instance> = serde_json::from_str(&content).with_context(|| {
                format!("Reading complete resource owners in {}", path.display())
            })?;
            let matching = exclusions
                .iter()
                .map(|(registry, _, _)| bound.same_target(registry))
                .collect::<Result<Vec<_>>>()?;
            protection.extend(rows.iter().filter(|row| {
                let mut excluded = false;
                for (index, (_, id, generation)) in exclusions.iter().enumerate() {
                    if matching[index] && row.id == *id && row.lifecycle_generation == *generation {
                        if let Some(matched) = &mut matched {
                            matched[index] = true;
                        }
                        excluded = true;
                    }
                }
                !excluded
            }))?;
            seen.push(bound);
        }
        anyhow::ensure!(selected_seen, "Selected session registry is unavailable");
        anyhow::ensure!(
            matched.is_none_or(|matched| matched.into_iter().all(|found| found)),
            "Selected batch member changed before cleanup"
        );
        protection.validate()?;
        Ok(protection)
    }

    pub fn load(&self) -> Result<Vec<Instance>> {
        self.load_instances(ReadPolicy::RecoverRead)
    }

    /// Read valid session rows without quarantine, repair, or writes.
    pub(crate) fn load_instances_readonly(&self) -> Result<Vec<Instance>> {
        self.load_instances(ReadPolicy::ReadOnly)
    }

    pub(crate) fn load_instances_readonly_cached(
        &self,
        cache: &mut SessionsFileCache,
    ) -> Result<Vec<Instance>> {
        let files = self
            .files
            .as_deref()
            .context("profile store is not bound")?;
        self.load_cached_instances(files, ReadPolicy::ReadOnly, cache)
    }

    fn load_cached_instances(
        &self,
        files: &ProfileFiles,
        policy: ReadPolicy<'_>,
        cache: &mut SessionsFileCache,
    ) -> Result<Vec<Instance>> {
        let stamp_file = || {
            files
                .sessions
                .stamp()
                .with_context(|| crate::session::LoadSource(self.sessions_path.clone()))
        };
        let read_started = cache.now();
        let stamp = stamp_file()?;
        let complete = matches!(policy, ReadPolicy::Complete(_));
        if let (Some(stamp), Some((cached, strict, rows))) = (&stamp, &cache.entry) {
            if cached == stamp && *strict == complete {
                return Ok(rows.clone());
            }
        }
        cache.entry = None;
        let first_seen = match &cache.first_seen {
            Some((seen, at)) if Some(seen) == stamp.as_ref() => *at,
            _ => {
                let at = cache.now();
                cache.first_seen = stamp.clone().map(|stamp| (stamp, at));
                at
            }
        };
        #[cfg(test)]
        {
            cache.reads += 1;
            if let Some(hook) = cache.around_read.as_mut() {
                hook(true);
            }
        }
        let rows = self.load_instances(policy)?;
        #[cfg(test)]
        if let Some(hook) = cache.around_read.as_mut() {
            hook(false);
        }
        // Writes sharing a stamp fall in one filesystem timestamp tick, which closes
        // within a tick of first seeing it whatever the filesystem clock's offset.
        let settled = read_started >= first_seen + SessionsFileCache::TIMESTAMP_TICK;
        tracing::debug!(
            target: "session.inventory",
            profile = %self.profile,
            has_stamp = stamp.is_some(),
            settled,
            rows = rows.len(),
            "parsed the sessions inventory instead of reusing the cache"
        );
        if let Some(stamp) = stamp.filter(|_| settled) {
            if stamp_file()?.as_ref() == Some(&stamp) {
                cache.entry = Some((stamp, complete, rows.clone()));
            }
        }
        Ok(rows)
    }

    /// Read group metadata without reading sessions or writing quarantine files.
    pub fn load_groups_readonly(&self) -> Result<Vec<Group>> {
        self.load_rows(
            &self.sessions_path.with_file_name("groups.json"),
            ReadPolicy::ReadOnly,
            "group",
            self.files.as_deref().map(|files| &files.groups),
            |_| Ok(()),
            |_| Ok(()),
        )
    }

    fn profile_files<'a>(&'a self, policy: ReadPolicy<'a>) -> Option<&'a ProfileFiles> {
        match policy {
            ReadPolicy::Recover | ReadPolicy::RecoverRead | ReadPolicy::ReadOnly => {
                self.files.as_deref()
            }
            ReadPolicy::Complete(files) => Some(files),
        }
    }

    fn on_corrupt_session(row: &serde_json::Value) -> Result<()> {
        anyhow::ensure!(
            !row.get("terminal_handoff")
                .is_some_and(|intent| !intent.is_null()),
            "row retains terminal handoff authority and cannot be decoded"
        );
        Ok(())
    }

    fn load_instances(&self, policy: ReadPolicy<'_>) -> Result<Vec<Instance>> {
        let mut instances: Vec<Instance> = self.load_rows(
            &self.sessions_path,
            policy,
            "session",
            self.profile_files(policy).map(|files| &files.sessions),
            |instance: &Instance| {
                if let Some(intent) = &instance.terminal_handoff {
                    intent.validate_relationships().with_context(|| {
                        format!("invalid terminal handoff for session {}", instance.id)
                    })?;
                }
                Ok(())
            },
            Self::on_corrupt_session,
        )?;
        for instance in &mut instances {
            // `source_profile` is never persisted, so a loaded row
            // would otherwise resolve its agent against the default
            // profile rather than the store it came from.
            instance.source_profile = self.profile.clone();
            instance.set_file_watch(self.file_watch.clone());
        }
        Ok(instances)
    }

    fn load_rows<T: serde::de::DeserializeOwned>(
        &self,
        path: &Path,
        policy: ReadPolicy<'_>,
        kind: &str,
        source: Option<&super::anchored_fs::ResolvedDataFile>,
        validate: impl Fn(&T) -> Result<()>,
        on_corrupt: impl Fn(&serde_json::Value) -> Result<()>,
    ) -> Result<Vec<T>> {
        let result = (|| {
            let content = match source {
                Some(source) => source.read()?,
                None => read_nonempty(path)?,
            };
            let Some(content) = content else {
                return Ok(Vec::new());
            };
            if matches!(policy, ReadPolicy::Complete(_)) {
                let rows: Vec<T> = serde_json::from_str(&content)?;
                for row in &rows {
                    validate(row)?;
                }
                return Ok(rows);
            }
            if content.trim().is_empty() {
                return Ok(Vec::new());
            }
            let rows: Vec<serde_json::Value> = serde_json::from_str(&content)?;
            let mut valid = Vec::with_capacity(rows.len());
            let mut corrupt = Vec::new();
            for (index, row) in rows.into_iter().enumerate() {
                match T::deserialize(&row) {
                    Ok(row) => {
                        validate(&row)?;
                        valid.push(row);
                    }
                    Err(error) => {
                        if let Err(refusal) = on_corrupt(&row) {
                            return Err(anyhow::Error::from(error).context(refusal).context(
                                format!("cannot decode {kind} row {index} in {}", path.display()),
                            ));
                        }
                        tracing::warn!(target: "session.store", profile = %self.profile, row = index, %error, %kind, path = %path.display(), "skipping corrupt stored row");
                        corrupt.push(row);
                    }
                }
            }
            if !corrupt.is_empty()
                && matches!(policy, ReadPolicy::Recover | ReadPolicy::RecoverRead)
            {
                let quarantine = path.with_file_name(format!("{kind}s.corrupt.jsonl"));
                let preserved = Self::write_corrupt_rows_quarantine(
                    &quarantine,
                    &corrupt,
                    kind,
                    self.profile_files(policy).map(|files| &files.directory),
                );
                match (preserved, policy) {
                    (Err(error), ReadPolicy::RecoverRead) => {
                        tracing::warn!(target: "session.store", profile = %self.profile, %kind, %error, "could not preserve corrupt rows; returning the healthy rows");
                    }
                    (preserved, _) => preserved?,
                }
            }
            Ok(valid)
        })();
        result.map_err(|error: anyhow::Error| {
            error.context(crate::session::LoadSource(path.to_path_buf()))
        })
    }

    /// Merge the current corrupt set into the sidecar by exact line, so earlier
    /// quarantined rows survive and repeated recovery reads do not grow it.
    /// Fails closed: the sidecar holds the only copy of the corrupt rows.
    fn write_corrupt_rows_quarantine(
        path: &Path,
        rows: &[serde_json::Value],
        row_kind: &str,
        directory: Option<&super::anchored_fs::AnchoredDir>,
    ) -> Result<()> {
        let mut lines: Vec<Vec<u8>> = Vec::new();
        let mut known = std::collections::HashSet::new();
        let mut keep = |line: &[u8]| {
            let added = !line.is_empty() && known.insert(line.to_vec());
            if added {
                lines.push(line.to_vec());
            }
            added
        };

        let target = match directory {
            Some(directory) => Some(
                path.file_name()
                    .context("quarantine needs a leaf")
                    .and_then(|leaf| directory.resolve_file(leaf))
                    .with_context(|| format!("resolving {row_kind} quarantine file"))?,
            ),
            None => None,
        };
        let existing = match &target {
            Some(target) => target.read_recovery_bytes(),
            None => match fs::metadata(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
                // A FIFO would block the read forever.
                Ok(metadata) if !metadata.is_file() => {
                    Err(anyhow::anyhow!("quarantine file is not a regular file"))
                }
                Ok(_) => fs::read(path).map(Some).map_err(anyhow::Error::from),
            },
        };
        existing
            .with_context(|| format!("reading {row_kind} quarantine file {}", path.display()))?
            .iter()
            .flat_map(|bytes| bytes.split(|b| *b == b'\n'))
            .for_each(|line| {
                keep(line);
            });
        let mut grew = false;
        for row in rows {
            match serde_json::to_string(row) {
                Ok(line) => grew |= keep(line.as_bytes()),
                Err(e) => tracing::warn!(
                    error = %e,
                    row_kind = %row_kind,
                    "failed to serialise corrupt row for quarantine"
                ),
            }
        }
        if !grew {
            return Ok(());
        }

        let mut buf = Vec::new();
        for line in &lines {
            buf.extend_from_slice(line);
            buf.push(b'\n');
        }
        // Keep the recovery copy atomic.
        let written = match target {
            Some(target) => target.replace_preserving_permissions(&buf),
            None => atomic_write(path, &buf),
        };
        written.with_context(|| format!("writing {row_kind} quarantine file {}", path.display()))
    }

    pub fn load_with_groups(&self) -> Result<(Vec<Instance>, Vec<Group>)> {
        self.load_bundle(ReadPolicy::RecoverRead)
    }

    pub(crate) fn load_complete_with_groups(&self) -> Result<(Vec<Instance>, Vec<Group>)> {
        self.load_complete_with_groups_inner(None)
    }

    pub(crate) fn load_complete_with_groups_cached(
        &self,
        cache: &mut SessionsFileCache,
    ) -> Result<(Vec<Instance>, Vec<Group>)> {
        self.load_complete_with_groups_inner(Some(cache))
    }

    fn load_complete_with_groups_inner(
        &self,
        cache: Option<&mut SessionsFileCache>,
    ) -> Result<(Vec<Instance>, Vec<Group>)> {
        let opened;
        let files = match self.files.as_deref() {
            Some(files) => files,
            None => {
                opened = ProfileFiles::open(&self.sessions_path, ProfileRootPolicy::Canonical)?;
                &opened
            }
        };
        let (file, path) = files
            .directory
            .open_lock(std::ffi::OsStr::new(STORAGE_LOCK_FILENAME))?;
        let _flock = acquire_open_storage_shared_flock(file, &path)?;
        let instances = match cache {
            Some(cache) => self.load_cached_instances(files, ReadPolicy::Complete(files), cache)?,
            None => self.load_instances(ReadPolicy::Complete(files))?,
        };
        let groups = self.load_rows(
            &self.sessions_path.with_file_name("groups.json"),
            ReadPolicy::Complete(files),
            "group",
            Some(&files.groups),
            |_| Ok(()),
            |_| Ok(()),
        )?;
        files.verify_current(&self.sessions_path)?;
        Ok((instances, groups))
    }

    /// Read every session row without taking the storage flock, failing on any
    /// row that cannot be decoded instead of skipping it.
    pub(crate) fn load_instances_complete(&self) -> Result<Vec<Instance>> {
        let opened;
        let files = match self.files.as_deref() {
            Some(files) => files,
            None => {
                opened = ProfileFiles::open(&self.sessions_path, ProfileRootPolicy::Canonical)?;
                &opened
            }
        };
        self.load_instances(ReadPolicy::Complete(files))
    }

    pub(crate) fn verify_bound_profile(&self) -> Result<()> {
        self.files
            .as_deref()
            .context("profile store is not bound")?
            .verify_current(&self.sessions_path)
    }

    pub(crate) fn confirm_sessions_directory_durable(&self) -> Result<()> {
        let files = self
            .files
            .as_deref()
            .context("profile store is not bound")?;
        files.verify_current(&self.sessions_path)?;
        files.sessions.sync_parent()?;
        files.verify_current(&self.sessions_path)
    }

    #[allow(
        clippy::unnecessary_cast,
        reason = "Darwin device IDs are signed; the bound identity is portable u64"
    )]
    pub(crate) fn bound_profile_identity(&self) -> Result<(u64, u64)> {
        let (device, inode) = self
            .files
            .as_deref()
            .context("profile store is not bound")?
            .directory
            .identity()?;
        Ok((device as u64, inode as u64))
    }

    pub(crate) fn read_sandbox_checkpoint(
        &self,
        pending: &serde_json::Value,
        registry_lock: &StorageFlock,
        transition: &StorageTransition,
    ) -> Result<(Vec<Instance>, Vec<Group>)> {
        transition.verify_storage(self)?;
        self.verify_bound_profile()?;
        let files = self
            .files
            .as_deref()
            .context("profile store is not bound")?;
        let (file, _) = files
            .directory
            .open_lock(std::ffi::OsStr::new(STORAGE_LOCK_FILENAME))?;
        anyhow::ensure!(
            same_filesystem_identity(&file.metadata()?, &registry_lock.file.metadata()?),
            "sandbox checkpoint does not hold this registry lock"
        );
        let mut rows: Vec<Instance> = serde::Deserialize::deserialize(pending)?;
        for row in &mut rows {
            row.set_file_watch(self.file_watch.clone());
        }
        let groups = self.load_rows(
            &self.sessions_path.with_file_name("groups.json"),
            ReadPolicy::Complete(files),
            "group",
            Some(&files.groups),
            |_| Ok(()),
            |_| Ok(()),
        )?;
        self.verify_bound_profile()?;
        Ok((rows, groups))
    }

    pub(crate) fn write_sandbox_checkpoint(
        &self,
        bytes: &[u8],
        transition: &StorageTransition,
    ) -> Result<()> {
        transition.verify_storage(self)?;
        self.verify_bound_profile()?;
        let sessions = &self
            .files
            .as_deref()
            .context("profile store is not bound")?
            .sessions;
        sessions.replace_preserving_permissions(bytes)?;
        sessions.sync_parent()?;
        self.verify_bound_profile()
    }
    fn load_bundle(&self, policy: ReadPolicy<'_>) -> Result<(Vec<Instance>, Vec<Group>)> {
        let instances = self.load_instances(policy)?;
        let groups = self.load_rows(
            &self.sessions_path.with_file_name("groups.json"),
            policy,
            "group",
            self.profile_files(policy).map(|files| &files.groups),
            |_| Ok(()),
            |_| Ok(()),
        )?;
        Ok((instances, groups))
    }

    /// Serialize both files before writing groups, then sessions, under the storage locks.
    /// A second-file failure can leave a partial commit; notifications follow each write.
    pub fn update<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        self.update_with_policy(ReadPolicy::Recover, f)
            .map(|(result, _, _)| result)
    }

    /// Like [`Self::update`], but refuses to rewrite a store holding an undecodable row.
    pub(crate) fn update_complete<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        self.update_with_snapshot(f).map(|(result, _, _)| result)
    }

    /// Return the committed rows and groups without rereading after releasing the flock.
    pub(crate) fn update_with_snapshot<F, R>(&self, f: F) -> Result<(R, Vec<Instance>, Vec<Group>)>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        self.acquire_write_transition()?
            .update_with_snapshot(self, f)
    }

    pub(crate) fn acquire_write_transition(&self) -> Result<StorageTransition> {
        let profile_dir = self
            .sessions_path
            .parent()
            .context("sessions path needs a parent")?;
        let (file, path) = open_existing_storage_lock_file(
            app_dir_for_profile_dir(profile_dir),
            crate::migrations::v027_isolate_sandbox_stores::LOCK,
        )?;
        Ok(StorageTransition {
            flock: acquire_open_storage_shared_flock(file, &path)?,
        })
    }

    fn update_snapshot_under_transition<F, R>(&self, f: F) -> Result<(R, Vec<Instance>, Vec<Group>)>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        let opened;
        let files = match self.files.as_deref() {
            Some(files) => files,
            None => {
                opened = ProfileFiles::open(&self.sessions_path, ProfileRootPolicy::Canonical)?;
                &opened
            }
        };
        self.update_under_transition(ReadPolicy::Complete(files), f)
    }

    fn update_with_policy<F, R>(
        &self,
        policy: ReadPolicy<'_>,
        f: F,
    ) -> Result<(R, Vec<Instance>, Vec<Group>)>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        let _transition = self.acquire_write_transition()?;
        self.update_under_transition(policy, f)
    }

    fn update_under_transition<F, R>(
        &self,
        policy: ReadPolicy<'_>,
        f: F,
    ) -> Result<(R, Vec<Instance>, Vec<Group>)>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        #[cfg(test)]
        let _mu = crate::session::test_support::lock_reporting_contention(&self.save_lock, || {
            report_lock_contention_for_test(&self.sessions_path)
        })
        .unwrap_or_else(|error| error.into_inner());
        #[cfg(not(test))]
        let _mu = self
            .save_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile_dir = self.sessions_path.parent().ok_or_else(|| {
            anyhow!(
                "sessions_path missing parent: {}",
                self.sessions_path.display()
            )
        })?;
        if let ReadPolicy::Complete(files) = policy {
            files.verify_current(&self.sessions_path)?;
        }
        let files = self.profile_files(policy);
        let _flock = if let Some(files) = files {
            let (file, path) = files
                .directory
                .open_lock(std::ffi::OsStr::new(STORAGE_LOCK_FILENAME))?;
            acquire_open_storage_flock(file, &path)?
        } else {
            acquire_storage_flock(profile_dir, STORAGE_LOCK_FILENAME)?
        };
        self.update_under_lock(policy, f)
    }

    /// Apply one storage mutation while the caller already owns this profile's
    /// in-process save lock and cross-process storage flock.
    fn update_under_lock<F, R>(
        &self,
        policy: ReadPolicy<'_>,
        f: F,
    ) -> Result<(R, Vec<Instance>, Vec<Group>)>
    where
        F: FnOnce(&mut Vec<Instance>, &mut Vec<Group>) -> Result<R>,
    {
        let (mut instances, mut groups) = self.load_bundle(policy)?;
        let groups_before = groups.clone();
        let observed = super::lifecycle::observing().then(|| {
            let profile = super::config::effective_profile(&self.profile);
            let before = super::lifecycle::rows_of(&instances, &profile);
            (profile, before)
        });
        let result = f(&mut instances, &mut groups)?;

        // Serialization failure must leave both files untouched.
        let instances_buf = serde_json::to_vec_pretty(&instances)?;
        let groups_changed = groups != groups_before;
        let groups_buf = if groups_changed {
            Some(serde_json::to_vec_pretty(&groups)?)
        } else {
            None
        };

        // Groups first: partial commits leave orphan groups, not missing targets.
        if let Some(buf) = groups_buf {
            let groups_path = self.sessions_path.with_file_name("groups.json");
            match self.profile_files(policy) {
                Some(files) => {
                    files.groups.replace_preserving_permissions(&buf)?;
                    files.groups.sync_parent()?;
                }
                None => atomic_write(&groups_path, &buf)?,
            }
            self.file_watch.notify_local_change(&groups_path);
        }
        #[cfg(test)]
        if WRITE_FAILURES_FOR_TEST
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&self.sessions_path)
        {
            anyhow::bail!("injected sessions write failure");
        }

        match self.profile_files(policy) {
            Some(files) => {
                files
                    .sessions
                    .replace_preserving_permissions(&instances_buf)?;
                files.sessions.sync_parent()?;
            }
            None => atomic_write(&self.sessions_path, &instances_buf)?,
        }
        self.file_watch.notify_local_change(&self.sessions_path);
        if let ReadPolicy::Complete(files) = policy {
            files.verify_current(&self.sessions_path)?;
        }
        if let Some((profile, before)) = observed {
            let after = super::lifecycle::rows_of(&instances, &profile);
            super::lifecycle::notify_commit(&profile, &before, &after);
        }
        Ok((result, instances, groups))
    }

    /// Move one session after validating its final identity under both store locks.
    fn move_instances_to_inner<F, B, S>(
        &self,
        target: &Storage,
        changes: &[(Instance, Instance)],
        plan: MoveTransactionPlan<'_>,
        validate_target: F,
        before_commit: B,
        mut sync_target_parent: S,
    ) -> Result<ProfileMoveCommit>
    where
        F: FnOnce(&[Instance], &mut [Instance]) -> Result<()>,
        B: FnOnce(&[Instance]) -> Result<()>,
        S: FnMut(&Path) -> Result<()>,
    {
        if self.profile == target.profile {
            return Err(ProfileMoveRejected("source and target profile are the same").into());
        }
        let (source_policy, target_policy) = if let Some(transition) = plan.transition {
            transition.verify_storage(self)?;
            transition.verify_storage(target)?;
            (
                ReadPolicy::Complete(
                    self.files
                        .as_deref()
                        .context("native source store is not bound")?,
                ),
                ReadPolicy::Complete(
                    target
                        .files
                        .as_deref()
                        .context("native target store is not bound")?,
                ),
            )
        } else {
            (ReadPolicy::Recover, ReadPolicy::Recover)
        };
        let source_files = self.profile_files(source_policy);
        let target_files = target.profile_files(target_policy);
        if let Some(files) = source_files {
            files.verify_current(&self.sessions_path)?;
        }
        if let Some(files) = target_files {
            files.verify_current(&target.sessions_path)?;
        }
        let source_dir = self
            .sessions_path
            .parent()
            .ok_or_else(|| anyhow!("source sessions path has no parent"))?
            .canonicalize()?;
        let target_dir = target
            .sessions_path
            .parent()
            .ok_or_else(|| anyhow!("target sessions path has no parent"))?
            .canonicalize()?;
        if source_dir == target_dir || paths_share_filesystem_identity(&source_dir, &target_dir)? {
            return Err(anyhow!(
                "source and target profiles resolve to the same physical directory"
            ));
        }
        let (first, first_files, second, second_files) = if source_dir < target_dir {
            (self, source_files, target, target_files)
        } else {
            (target, target_files, self, source_files)
        };
        let first_dir = first
            .sessions_path
            .parent()
            .ok_or_else(|| anyhow!("sessions path has no parent"))?;
        let second_dir = second
            .sessions_path
            .parent()
            .ok_or_else(|| anyhow!("sessions path has no parent"))?;
        let _transition_flocks = if plan.transition.is_some() {
            Vec::new()
        } else {
            acquire_transition_flocks_for_profile_dirs(&[first_dir, second_dir])?
        };
        let _first_mu = first
            .save_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _second_mu = second
            .save_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (first_lock_file, first_lock_path) = match first_files {
            Some(files) => files
                .directory
                .open_lock(std::ffi::OsStr::new(STORAGE_LOCK_FILENAME))?,
            None => open_storage_lock_file(first_dir, STORAGE_LOCK_FILENAME)?,
        };
        let (second_lock_file, second_lock_path) = match second_files {
            Some(files) => files
                .directory
                .open_lock(std::ffi::OsStr::new(STORAGE_LOCK_FILENAME))?,
            None => open_storage_lock_file(second_dir, STORAGE_LOCK_FILENAME)?,
        };
        if same_filesystem_identity(&first_lock_file.metadata()?, &second_lock_file.metadata()?) {
            return Err(anyhow!(
                "source and target profiles resolve to the same physical storage lock"
            ));
        }
        let _first_flock = acquire_open_storage_flock(first_lock_file, &first_lock_path)?;
        let _second_flock = acquire_open_storage_flock(second_lock_file, &second_lock_path)?;
        if let Some(files) = source_files {
            files.verify_current(&self.sessions_path)?;
        }
        if let Some(files) = target_files {
            files.verify_current(&target.sessions_path)?;
        }
        let source_groups_path = self.sessions_path.with_file_name("groups.json");
        let target_groups_path = target.sessions_path.with_file_name("groups.json");
        let source_sessions_file = MoveDataFile {
            path: &self.sessions_path,
            bound: source_files.map(|files| &files.sessions),
        };
        let source_groups_file = MoveDataFile {
            path: &source_groups_path,
            bound: source_files.map(|files| &files.groups),
        };
        let target_sessions_file = MoveDataFile {
            path: &target.sessions_path,
            bound: target_files.map(|files| &files.sessions),
        };
        let target_groups_file = MoveDataFile {
            path: &target_groups_path,
            bound: target_files.map(|files| &files.groups),
        };
        let data_files = [
            &source_sessions_file,
            &source_groups_file,
            &target_sessions_file,
            &target_groups_file,
        ];
        for (index, left) in data_files.iter().enumerate() {
            for right in &data_files[index + 1..] {
                let same_bound_target = match (left.bound, right.bound) {
                    (Some(left), Some(right)) => left.same_target(right)?,
                    _ => false,
                };
                if same_bound_target
                    || existing_paths_share_filesystem_identity(left.path, right.path)?
                {
                    anyhow::bail!("profile move registries resolve to the same physical file");
                }
            }
        }
        let (mut source_instances, mut source_groups) = self.load_bundle(source_policy)?;
        let (mut target_instances, mut target_groups) = target.load_bundle(target_policy)?;
        let mut ids = std::collections::HashSet::with_capacity(changes.len());
        let moved_start = target_instances.len();
        target_instances.reserve(changes.len());
        for (before, after) in changes {
            if !ids.insert(before.id.as_str()) {
                return Err(
                    ProfileMoveRejected("duplicate session id in profile move batch").into(),
                );
            }
            let source = source_instances
                .iter()
                .find(|instance| instance.id == before.id)
                .ok_or(ProfileMoveRejected("Session not found in source profile"))?;
            if target_instances[..moved_start]
                .iter()
                .any(|instance| instance.id == before.id)
            {
                return Err(ProfileMoveRejected("Session already exists in target profile").into());
            }
            if source.terminal_handoff.is_some() {
                return Err(ProfileMoveRejected("terminal handoff is pending").into());
            }
            let mut candidate = source.clone();
            if plan.profile.merge_complete_post {
                candidate.merge_profile_move_diff(before, after, plan.profile.account_swap);
            } else {
                candidate.merge_profile_move_user_action_diff(before, after);
            }
            candidate.source_profile.clone_from(&target.profile);
            target_instances.push(candidate);
        }
        if plan.profile.group_move.move_subtree {
            let source_prefix = format!("{}/", plan.profile.group_move.source_path);
            let locked_members: std::collections::HashSet<&str> = source_instances
                .iter()
                .filter(|instance| {
                    instance.group_path == plan.profile.group_move.source_path
                        || instance.group_path.starts_with(&source_prefix)
                })
                .map(|instance| instance.id.as_str())
                .collect();
            if locked_members.is_empty()
                && !source_groups.iter().any(|group| {
                    group.path == plan.profile.group_move.source_path
                        || group.path.starts_with(&source_prefix)
                })
            {
                return Err(ProfileMoveRejected("Source group no longer exists").into());
            }
            if plan.profile.group_move.source_path != plan.profile.group_move.target_path {
                let target_prefix = format!("{}/", plan.profile.group_move.target_path);
                let matches_target = |path: &str| {
                    path == plan.profile.group_move.target_path || path.starts_with(&target_prefix)
                };
                if target_groups
                    .iter()
                    .any(|group| matches_target(&group.path))
                    || target_instances[..moved_start]
                        .iter()
                        .any(|instance| matches_target(&instance.group_path))
                {
                    return Err(ProfileMoveRejected("Target group already exists").into());
                }
            }
            if locked_members != ids {
                return Err(ProfileMoveRejected(
                    "group membership changed while the cross-profile move was pending",
                )
                .into());
            }
        }
        {
            let (existing, moved) = target_instances.split_at_mut(moved_start);
            validate_target(existing, moved)?;
        }
        if let Some(files) = source_files {
            files.verify_current(&self.sessions_path)?;
        }
        if let Some(files) = target_files {
            files.verify_current(&target.sessions_path)?;
        }

        let source_groups_before = serde_json::to_vec_pretty(&source_groups)?;
        let target_instances_before = serde_json::to_vec_pretty(&target_instances[..moved_start])?;
        let target_groups_before = serde_json::to_vec_pretty(&target_groups)?;

        let source_instances_before = serde_json::to_vec_pretty(&source_instances)?;
        source_instances.retain(|instance| !ids.contains(instance.id.as_str()));
        apply_group_move(
            plan.profile.group_move,
            &source_instances,
            &mut source_groups,
            &target_instances,
            &mut target_groups,
        );
        let source_instances_after = serde_json::to_vec_pretty(&source_instances)?;
        let source_groups_after = serde_json::to_vec_pretty(&source_groups)?;
        let moved = &target_instances[moved_start..];
        let target_instances_after = serde_json::to_vec_pretty(&target_instances)?;
        let target_groups_after = serde_json::to_vec_pretty(&target_groups)?;
        let source_groups_changed = source_groups_after != source_groups_before;
        let target_groups_changed = target_groups_after != target_groups_before;
        // Record the intent before external effects or target publication.
        let journal_entry = super::move_journal::MoveJournalEntry {
            version: super::move_journal::MOVE_JOURNAL_VERSION,
            ids: {
                let mut ids: Vec<String> = ids.iter().map(|id| (*id).to_string()).collect();
                ids.sort();
                ids
            },
            source_profile: self.profile.clone(),
            target_profile: target.profile.clone(),
            source_sessions_path: self.sessions_path.clone(),
            target_sessions_path: target.sessions_path.clone(),
            group_move_source_path: plan.profile.group_move.source_path.clone(),
            group_move_target_path: plan.profile.group_move.target_path.clone(),
            group_move_subtree: plan.profile.group_move.move_subtree,
            created_at_epoch_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
        };
        let journal_path = super::move_journal::record(&journal_entry, &self.sessions_path)
            .context(
                "recording the durable move journal failed; no move effect or profile row changed",
            )?;
        #[cfg(test)]
        test_crash_point("profile-move-journal");
        // The durable journal precedes every mutation, including the external
        // worktree/container effect. If the effect fails or partially lands,
        // the retained journal proves which profiles the recovery may inspect.
        before_commit(moved)?;

        let resolved_target_groups_path = if target_groups_changed {
            target_groups_file.write(&target_groups_after)?
        } else {
            None
        };
        let resolved_target_sessions_path = match target_sessions_file
            .write(&target_instances_after)
        {
            Ok(path) => path,
            Err(target_error) => {
                if target_groups_changed {
                    if let Err(rollback_error) = target_groups_file.restore(
                        &target_groups_before,
                        || "target group rollback failed".to_string(),
                        || "target group rollback was not durable".to_string(),
                    ) {
                        return Err(anyhow!(
                            "target profile write failed ({target_error}); target group rollback also failed or was not durable ({rollback_error})"
                        ));
                    }
                }
                return Err(target_error);
            }
        };
        if target_groups_changed {
            target_groups_file.sync_target(
                resolved_target_groups_path.as_deref(),
                &mut sync_target_parent,
            )?;
        }
        target_sessions_file.sync_target(
            resolved_target_sessions_path.as_deref(),
            &mut sync_target_parent,
        )?;
        #[cfg(test)]
        test_crash_point("profile-move-target");
        if target_groups_changed {
            target.file_watch.notify_local_change(&target_groups_path);
        }
        target.file_watch.notify_local_change(&target.sessions_path);

        if source_groups_changed {
            let source_group_result = source_groups_file
                .write(&source_groups_after)
                .and_then(|_| source_groups_file.sync_parent());
            if let Err(source_group_error) = source_group_result {
                source_groups_file.restore(&source_groups_before, || {
                    format!(
                        "source group write failed ({source_group_error}); source group rollback failed"
                    )
                }, || {
                    format!(
                        "source group write failed ({source_group_error}); source group rollback was not durable"
                    )
                })?;
                target_sessions_file.restore(&target_instances_before, || {
                    format!(
                        "source group write failed ({source_group_error}); target session rollback failed"
                    )
                }, || {
                    format!(
                        "source group write failed ({source_group_error}); target session rollback was not durable"
                    )
                })?;
                if target_groups_changed {
                    target_groups_file.restore(&target_groups_before, || {
                        format!(
                            "source group write failed ({source_group_error}); target group rollback failed"
                        )
                    }, || {
                        format!(
                            "source group write failed ({source_group_error}); target group rollback was not durable"
                        )
                    })?;
                }
                self.file_watch.notify_local_change(&source_groups_path);
                target.file_watch.notify_local_change(&target.sessions_path);
                if target_groups_changed {
                    target.file_watch.notify_local_change(&target_groups_path);
                }
                return Err(source_group_error);
            }
            #[cfg(test)]
            test_crash_point("profile-move-source-groups");
        }
        // Crash window #3459: dying here leaves the target published while
        // the source rows are not yet durably removed, i.e. the duplicate
        // state recovery must arbitrate.
        #[cfg(test)]
        test_crash_point("profile-move-source-sessions");
        if let Err(source_error) = source_sessions_file.write(&source_instances_after) {
            match self.load_instances(source_policy) {
                Ok(instances)
                    if moved
                        .iter()
                        .all(|candidate| instances.iter().all(|row| row.id != candidate.id)) =>
                {
                    tracing::warn!(target: "session.store", error = %source_error, "source profile write committed but could not be byte-verified");
                }
                Ok(_) => {
                    if source_groups_changed {
                        source_groups_file.restore(&source_groups_before, || {
                            format!(
                                "source session write failed ({source_error}); source group rollback failed"
                            )
                        }, || {
                            format!(
                                "source session write failed ({source_error}); source group rollback was not durable"
                            )
                        })?;
                    }
                    target_sessions_file.restore(&target_instances_before, || {
                        format!(
                            "source session write failed ({source_error}); target session rollback failed"
                        )
                    }, || {
                        format!(
                            "source session write failed ({source_error}); target session rollback was not durable"
                        )
                    })?;
                    if target_groups_changed {
                        target_groups_file.restore(&target_groups_before, || {
                            format!(
                                "source session write failed ({source_error}); target group rollback failed"
                            )
                        }, || {
                            format!(
                                "source session write failed ({source_error}); target group rollback was not durable"
                            )
                        })?;
                    }
                    if source_groups_changed {
                        self.file_watch.notify_local_change(&source_groups_path);
                    }
                    target.file_watch.notify_local_change(&target.sessions_path);
                    if target_groups_changed {
                        target.file_watch.notify_local_change(&target_groups_path);
                    }
                    return Err(source_error);
                }
                Err(verify_error) => {
                    return Err(anyhow!(
                        "source profile write failed ({source_error}) and could not be verified ({verify_error}); target copies were retained"
                    ));
                }
            }
        }
        if let Err(sync_error) = source_sessions_file.sync_parent() {
            if source_groups_changed {
                source_groups_file.restore(&source_groups_before, || {
                    format!(
                        "source session directory sync failed ({sync_error}); source group restore failed"
                    )
                }, || {
                    format!(
                        "source session directory sync failed ({sync_error}); restored source groups were not durable"
                    )
                })?;
                self.file_watch.notify_local_change(&source_groups_path);
            }
            source_sessions_file.restore(&source_instances_before, || {
                format!(
                    "source session directory sync failed ({sync_error}); source row restore failed"
                )
            }, || {
                format!(
                    "source session directory sync failed ({sync_error}); restored source rows were not durable"
                )
            })?;
            self.file_watch.notify_local_change(&self.sessions_path);
            return Err(anyhow!(
                "source session removal was not durable ({sync_error}); source rows were restored and target copies retained"
            ));
        }
        if let Some(files) = source_files {
            files.verify_current(&self.sessions_path)?;
        }
        if let Some(files) = target_files {
            files.verify_current(&target.sessions_path)?;
        }
        // A retained journal can be reconciled without replaying the move.
        if let Err(error) = super::move_journal::consume(&journal_path) {
            tracing::warn!(
                target: "session.store",
                error = %error,
                "completed profile move could not consume its journal; recovery will discard it"
            );
        }
        if source_groups_changed {
            self.file_watch.notify_local_change(&source_groups_path);
        }
        self.file_watch.notify_local_change(&self.sessions_path);
        Ok(ProfileMoveCommit {
            source: (source_instances, source_groups),
            target: (target_instances, target_groups),
        })
    }
}

// Workspace ordering is stored at the app-data root, not per-profile.
fn workspace_ordering_path() -> Result<PathBuf> {
    Ok(get_app_dir()?.join("workspace-ordering.json"))
}

pub fn load_workspace_ordering() -> Result<WorkspaceOrdering> {
    let path = workspace_ordering_path()?;
    let result = (|| {
        if !path.exists() {
            return Ok(WorkspaceOrdering::default());
        }
        let content = fs::read_to_string(&path)?;
        if content.trim().is_empty() {
            return Ok(WorkspaceOrdering::default());
        }
        Ok(serde_json::from_str(&content)?)
    })();
    result.map_err(|error: anyhow::Error| error.context(crate::session::LoadSource(path)))
}

/// Mutate under the global workspace lock and return the exact committed ordering.
/// A closure error leaves the file untouched.
pub fn update_workspace_ordering<F, R>(f: F) -> Result<(R, WorkspaceOrdering)>
where
    F: FnOnce(&mut WorkspaceOrdering) -> Result<R>,
{
    let _mu = workspace_ordering_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let app_dir = get_app_dir()?;
    let _flock = acquire_storage_flock(&app_dir, WORKSPACE_LOCK_FILENAME)?;
    let mut ordering = load_workspace_ordering()?;
    let result = f(&mut ordering)?;
    save_workspace_ordering(&ordering)?;
    Ok((result, ordering))
}

fn save_workspace_ordering(ordering: &WorkspaceOrdering) -> Result<()> {
    let path = workspace_ordering_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = serde_json::to_string_pretty(ordering)?;
    atomic_write(&path, content.as_bytes())?;
    Ok(())
}

// Recent projects is a global most-recently-used store, written when a session is deleted so the
// project it lived in survives in the new-session wizard's Recent tab after its last session is
// gone.
const RECENT_PROJECTS_LOCK_FILENAME: &str = ".recent-projects.lock";
const RECENT_PROJECTS_CAP: usize = 20;

fn recent_projects_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn recent_projects_path() -> Result<PathBuf> {
    Ok(get_app_dir()?.join("recent-projects.json"))
}

#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, PartialEq)]
pub struct RecentProjectEntry {
    pub path: String,
    pub display_name: String,
    pub tool: String,
    /// RFC 3339, always UTC, so lexical order equals chronological order.
    pub last_used_at: String,
}

#[derive(serde::Deserialize, serde::Serialize, Default)]
struct RecentProjects {
    projects: Vec<RecentProjectEntry>,
}

/// Build a recent-project entry from a session being deleted, or `None` for
/// sessions that must never appear in the wizard Recent list: scratch
/// sessions (transient dirs) and multi-repo workspaces (they collapse to a
/// single path and re-selecting one would silently drop the other repos).
/// Mirrors the web client filter in `ProjectStep.tsx::collectRecentProjects`.
/// The path is the worktree's main repo when present, else the project path,
/// with any trailing slash trimmed so it keys identically to the client.
pub fn recent_project_entry_for(inst: &Instance) -> Option<RecentProjectEntry> {
    if inst.scratch || inst.workspace_info.is_some() {
        return None;
    }
    let raw = inst
        .worktree_info
        .as_ref()
        .map(|w| w.main_repo_path.as_str())
        .unwrap_or(inst.project_path.as_str());
    let trimmed = raw.trim_end_matches(['/', '\\']);
    let path = if trimmed.is_empty() { "/" } else { trimmed };
    let display_name = std::path::Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string();
    let last_used_at = inst
        .last_accessed_at
        .unwrap_or(inst.created_at)
        .to_rfc3339();
    Some(RecentProjectEntry {
        path: path.to_string(),
        display_name,
        tool: inst.tool.clone(),
        last_used_at,
    })
}

/// Upsert a recently used project, keyed by normalized path (newest
/// `last_used_at` wins), capped to the most recent `RECENT_PROJECTS_CAP`.
/// Best-effort from the caller's view: delete flows log and ignore errors.
pub fn record_recent_project(entry: RecentProjectEntry) -> Result<()> {
    let _mu = recent_projects_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let app_dir = get_app_dir()?;
    let _flock = acquire_storage_flock(&app_dir, RECENT_PROJECTS_LOCK_FILENAME)?;
    let mut store = load_recent_projects_inner()?;
    store.projects.retain(|p| p.path != entry.path);
    store.projects.push(entry);
    store
        .projects
        .sort_by(|a, b| b.last_used_at.cmp(&a.last_used_at));
    store.projects.truncate(RECENT_PROJECTS_CAP);
    save_recent_projects(&store)?;
    Ok(())
}

/// Persisted recent projects, newest first. Lock-free read; `atomic_write`
/// guarantees a consistent document. Callers still filter dead directories.
pub fn load_recent_projects() -> Result<Vec<RecentProjectEntry>> {
    Ok(load_recent_projects_inner()?.projects)
}

fn load_recent_projects_inner() -> Result<RecentProjects> {
    let path = recent_projects_path()?;
    if !path.exists() {
        return Ok(RecentProjects::default());
    }
    let content = fs::read_to_string(&path)?;
    if content.trim().is_empty() {
        return Ok(RecentProjects::default());
    }
    Ok(serde_json::from_str(&content)?)
}

fn save_recent_projects(store: &RecentProjects) -> Result<()> {
    let path = recent_projects_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = serde_json::to_string_pretty(store)?;
    atomic_write(&path, content.as_bytes())?;
    Ok(())
}

/// Outcome of one reconciliation pass over the loaded profiles.
#[derive(Debug, Default)]
pub(crate) struct ReconciliationOutcome {
    /// True when at least one journal-guided repair changed durable state, so
    /// the caller must reload from disk before publishing anything.
    pub(crate) repaired: bool,
    /// Duplicates that lack arbitration evidence and remain excluded.
    pub(crate) reports: Vec<DuplicateIdReport>,
}

/// One ambiguous copy of a duplicated session id.
#[derive(Debug, Clone)]
pub(crate) struct DuplicateCopy {
    pub(crate) profile: String,
    pub(crate) sessions_path: PathBuf,
    pub(crate) modified_at_epoch_ms: Option<u64>,
}

/// A duplicate id that could not be repaired automatically.
#[derive(Debug, Clone)]
pub(crate) struct DuplicateIdReport {
    pub(crate) id: String,
    pub(crate) copies: Vec<DuplicateCopy>,
}

impl DuplicateIdReport {
    /// Single-line, user-actionable summary naming every copy's profile,
    /// store file, and mtime. Written to the log by the reconciliation
    /// layer; the TUI surfaces a count marker derived from these reports.
    pub(crate) fn actionable_message(&self) -> String {
        let copies = self
            .copies
            .iter()
            .map(|copy| {
                let modified = copy
                    .modified_at_epoch_ms
                    .map(|ms| format!("mtime {ms}ms"))
                    .unwrap_or_else(|| "unknown mtime".to_string());
                format!(
                    "profile `{}` at {} ({modified})",
                    copy.profile,
                    copy.sessions_path.display()
                )
            })
            .collect::<Vec<String>>()
            .join(" and ");
        format!(
            "session id `{}` exists in multiple profiles without a usable move journal; \
             nothing was changed automatically. Resolve it manually by keeping one copy \
             and deleting the other from its sessions.json (and groups.json sidecar): {copies}",
            self.id
        )
    }
}
fn file_mtime_epoch_ms(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
}

/// Ids appearing more than once across `loaded` (within one profile or
/// across profiles), in deterministic first-seen order.
pub(crate) fn detect_duplicate_ids<'a>(
    loaded: impl IntoIterator<Item = (&'a str, &'a [Instance])>,
) -> Vec<String> {
    // Counts occurrences across every profile; an id repeated even within one profile is ambiguous
    // the same way (corrupt file or writer bug) and must surface, not silently fail closed.
    let mut order: Vec<String> = Vec::new();
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (_, instances) in loaded {
        for instance in instances {
            let count = counts.entry(instance.id.as_str()).or_insert_with(|| {
                order.push(instance.id.clone());
                0
            });
            *count += 1;
        }
    }
    order
        .into_iter()
        .filter(|id| counts[id.as_str()] > 1)
        .collect()
}

/// Journal evidence older than this is insufficient for arbitration (#3459):
/// an entry that outlived its move (leaked by a consume failure, a crash
/// before the TUI ever reloaded, CLI-only usage) must never delete a copy the
/// user created or edited afterwards. Expired entries degrade to the surfaced
/// legacy path. Generous by design: live residuals are consumed within one
/// reload of the crash.
const MOVE_JOURNAL_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// How long after journal creation a store mtime still counts as part of the
/// crashed transaction itself rather than a later user edit. Legit residuals
/// are written within seconds of record; edits beyond this slack degrade the
/// entry to surfaced legacy instead of arbitrating.
const MOVE_JOURNAL_MTIME_SLACK_MS: u64 = 5 * 60 * 1000;

/// Paths already reported as unusable this process lifetime, so a permanently
/// broken entry cannot produce ERROR spam and lock churn on every reload tick.
static UNUSABLE_JOURNAL_ENTRIES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn unusable_journal_entries_contains(path: &Path) -> bool {
    UNUSABLE_JOURNAL_ENTRIES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|seen| seen == path)
}

/// Paths whose repair failure has already been reported at ERROR level, so a
/// persistently failing (retrying) repair logs once per process.
static REPAIR_FAILURES_REPORTED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn mark_repair_failure_logged(path: &Path) -> bool {
    let mut seen = REPAIR_FAILURES_REPORTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if seen.iter().any(|seen| seen == path) {
        false
    } else {
        seen.push(path.to_path_buf());
        true
    }
}

fn mark_unusable_journal_entry(path: &Path) {
    let mut seen = UNUSABLE_JOURNAL_ENTRIES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !seen.iter().any(|seen| seen == path) {
        seen.push(path.to_path_buf());
    }
}

fn entry_age(entry: &super::move_journal::MoveJournalEntry) -> std::time::Duration {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default();
    std::time::Duration::from_millis(now_ms.saturating_sub(entry.created_at_epoch_ms))
}

/// Detect duplicates across the loaded profiles, run journal-guided repair
/// for the cases with durable evidence, and return reports for whatever
/// remains ambiguous. Repairs happen under the app-global identity lock, the
/// sorted per-session title/lifecycle locks, and each profile's own storage
/// flock (`Storage::update`). `repaired` tells the caller to reload from disk.
pub(crate) fn reconcile_profile_duplicates(
    loaded: &[(&str, &[Instance])],
    storages: &[(&str, &Storage)],
) -> ReconciliationOutcome {
    let mut outcome = ReconciliationOutcome::default();
    // Normalize to a name-sorted view so report and copy ordering are
    // deterministic regardless of how the caller iterates its storages.
    let mut normalized: Vec<(&str, &[Instance])> = loaded.to_vec();
    normalized.sort_by(|left, right| left.0.cmp(right.0));
    let duplicated = !detect_duplicate_ids(normalized.iter().copied()).is_empty();
    let scan = super::move_journal::scan(
        storages
            .iter()
            .map(|(_, storage)| storage.sessions_path().to_path_buf()),
    );
    let mut opaque_failure = !scan.unreadable_dirs.is_empty();
    for (dir, error) in scan.unreadable_dirs {
        tracing::warn!(
            target: "session.store",
            path = %dir.display(),
            error = %error,
            "move journal directory could not be listed; all arbitration is deferred"
        );
    }
    let mut valid_entries = Vec::new();
    for (path, parsed) in scan.entries {
        match parsed {
            Ok(entry) => valid_entries.push((path, entry)),
            Err(reason) => {
                opaque_failure = true;
                let already_reported = UNUSABLE_JOURNAL_ENTRIES
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .any(|unusable| unusable == &path);
                if !already_reported {
                    mark_unusable_journal_entry(&path);
                    tracing::error!(
                        target: "session.store",
                        path = %path.display(),
                        reason = %reason,
                        "opaque move journal evidence blocks arbitration for this reload"
                    );
                }
            }
        }
    }
    valid_entries.sort_by_key(|(path, entry)| {
        std::cmp::Reverse((
            entry.created_at_epoch_ms,
            super::move_journal::file_created_at_nanos(path).unwrap_or_default(),
        ))
    });
    if valid_entries.is_empty() && !duplicated {
        return outcome;
    }
    if !opaque_failure {
        let mut blocked_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (path, entry) in valid_entries {
            if entry.ids.iter().any(|id| blocked_ids.contains(id)) {
                // Shadowing is transitive across a multi-id batch.
                blocked_ids.extend(entry.ids.iter().cloned());
                tracing::debug!(
                    target: "session.store",
                    path = %path.display(),
                    "older move journal is shadowed by unresolved newer intent"
                );
                continue;
            }
            let already_unusable = UNUSABLE_JOURNAL_ENTRIES
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|unusable| unusable == &path);
            if already_unusable {
                blocked_ids.extend(entry.ids.iter().cloned());
                continue;
            }
            if entry_age(&entry) > MOVE_JOURNAL_MAX_AGE {
                mark_unusable_journal_entry(&path);
                blocked_ids.extend(entry.ids.iter().cloned());
                tracing::error!(
                    target: "session.store",
                    path = %path.display(),
                    ids = %entry.ids.join(","),
                    "expired move journal entry is insufficient evidence for arbitration; duplicates stay surfaced"
                );
                continue;
            }
            match repair_journal_entry(&entry, storages, &path) {
                Ok(true) => {
                    outcome.repaired = true;
                    tracing::info!(
                        target: "session.store",
                        ids = %entry.ids.join(","),
                        "reconciled interrupted profile move from its journal"
                    );
                }
                Ok(false) => {
                    blocked_ids.extend(entry.ids.iter().cloned());
                    tracing::debug!(
                        target: "session.store",
                        path = %path.display(),
                        "newer unresolved move intent blocks older overlapping journals"
                    );
                }
                Err(error) => {
                    blocked_ids.extend(entry.ids.iter().cloned());
                    if mark_repair_failure_logged(&path) {
                        tracing::error!(
                            target: "session.store",
                            path = %path.display(),
                            error = %error,
                            "journal-guided repair failed; older overlapping intent is blocked"
                        );
                    } else {
                        tracing::debug!(
                            target: "session.store",
                            path = %path.display(),
                            error = %error,
                            "journal-guided repair failed again"
                        );
                    }
                }
            }
        }
    }
    if !outcome.repaired {
        outcome.reports = duplicate_reports(&normalized, storages);
        return outcome;
    }
    let (reports, reload_succeeded) = reports_after_repair(&normalized, storages);
    outcome.reports = reports;
    if !reload_succeeded {
        // Keep the caller on its pre-repair loads so fail-closed reports can be
        // published instead of immediately repeating the same failed reload.
        outcome.repaired = false;
    }
    outcome
}

fn reports_after_repair(
    fallback: &[(&str, &[Instance])],
    storages: &[(&str, &Storage)],
) -> (Vec<DuplicateIdReport>, bool) {
    let mut reloaded: Vec<(String, Vec<Instance>)> = Vec::with_capacity(storages.len());
    for (_, storage) in storages {
        match storage.load() {
            Ok(instances) => reloaded.push((storage.profile.clone(), instances)),
            Err(error) => {
                tracing::error!(
                    target: "session.store",
                    profile = %storage.profile,
                    error = %error,
                    "post-repair reload failed; preserving the pre-repair duplicate report"
                );
                return (duplicate_reports(fallback, storages), false);
            }
        }
    }
    reloaded.sort_by(|left, right| left.0.cmp(&right.0));
    let reloaded_refs: Vec<(&str, &[Instance])> = reloaded
        .iter()
        .map(|(profile, instances)| (profile.as_str(), instances.as_slice()))
        .collect();
    (duplicate_reports(&reloaded_refs, storages), true)
}

/// Build one report per duplicated id with per-copy profile, store path, and
/// mtime. `loaded` must be sorted deterministically or first-seen order is
/// used as-is; reports follow `detect_duplicate_ids` order.
pub(crate) fn duplicate_reports(
    loaded: &[(&str, &[Instance])],
    storages: &[(&str, &Storage)],
) -> Vec<DuplicateIdReport> {
    let mut reports: Vec<DuplicateIdReport> = Vec::new();
    for id in detect_duplicate_ids(loaded.iter().copied()) {
        let copies = loaded
            .iter()
            .filter(|(_, instances)| instances.iter().any(|instance| instance.id == id))
            .filter_map(|(profile, _)| {
                let profile = *profile;
                storages
                    .iter()
                    .find(|(name, _)| *name == profile)
                    .map(|(_, storage)| storage)
            })
            .map(|storage| DuplicateCopy {
                profile: storage.profile.clone(),
                sessions_path: storage.sessions_path().to_path_buf(),
                modified_at_epoch_ms: file_mtime_epoch_ms(storage.sessions_path()),
            })
            .collect();
        reports.push(DuplicateIdReport { id, copies });
    }
    reports
}

/// True when `candidate` equals or contains `path` as an ancestor segment.
fn group_path_covers(candidate: &str, path: &str) -> bool {
    candidate == path || path.starts_with(&format!("{candidate}/"))
}

fn validate_recovery_journal(
    entry: &super::move_journal::MoveJournalEntry,
    source: &Storage,
    target: &Storage,
) -> Result<Option<String>> {
    let mut ids = std::collections::HashSet::with_capacity(entry.ids.len());
    for id in &entry.ids {
        if let Err(error) = super::validate_instance_id(id) {
            return Ok(Some(format!("invalid session id {id:?}: {error}")));
        }
        if !ids.insert(id.as_str()) {
            return Ok(Some(format!(
                "duplicate session id {id:?} in journal batch"
            )));
        }
    }
    if std::ptr::eq(source, target) || entry.source_profile == entry.target_profile {
        return Ok(Some(
            "source and target resolve to the same loaded store".to_string(),
        ));
    }
    let source_dir = source
        .sessions_path
        .parent()
        .ok_or_else(|| anyhow!("source sessions path has no parent"))?
        .canonicalize()?;
    let target_dir = target
        .sessions_path
        .parent()
        .ok_or_else(|| anyhow!("target sessions path has no parent"))?
        .canonicalize()?;
    if source_dir == target_dir || paths_share_filesystem_identity(&source_dir, &target_dir)? {
        return Ok(Some(
            "source and target resolve to the same physical profile directory".to_string(),
        ));
    }
    if existing_paths_share_filesystem_identity(source.sessions_path(), target.sessions_path())? {
        return Ok(Some(
            "source and target resolve to the same physical sessions file".to_string(),
        ));
    }
    Ok(None)
}

/// Run `f` while holding every store's save lock and storage flock, so no session row in any of
/// them can change until it returns. Locks are taken in the canonical-directory order profile
/// moves use.
pub(crate) fn with_storages_locked<R>(storages: &[Storage], f: impl FnOnce() -> R) -> Result<R> {
    let mut sorted = storages
        .iter()
        .map(|storage| {
            let dir = storage
                .sessions_path
                .parent()
                .ok_or_else(|| anyhow!("sessions path has no parent"))?;
            fs::create_dir_all(dir)?;
            Ok((dir.canonicalize()?, storage))
        })
        .collect::<Result<Vec<_>>>()?;
    sorted.sort_by(|(left, _), (right, _)| left.cmp(right));
    sorted.dedup_by(|(left, _), (right, _)| left == right);

    let dirs: Vec<&Path> = sorted.iter().map(|(dir, _)| dir.as_path()).collect();
    let _transition_flocks = acquire_transition_flocks_for_profile_dirs(&dirs)?;
    let _mutexes: Vec<_> = sorted
        .iter()
        .map(|(_, storage)| {
            storage
                .save_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        })
        .collect();
    let mut held: Vec<(fs::Metadata, StorageFlock)> = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let (file, path) = open_storage_lock_file(dir, STORAGE_LOCK_FILENAME)?;
        let metadata = file.metadata()?;
        // A second flock on a shared lock file would wait on this thread forever.
        if held
            .iter()
            .any(|(other, _)| same_filesystem_identity(other, &metadata))
        {
            continue;
        }
        held.push((metadata, acquire_open_storage_flock(file, &path)?));
    }
    Ok(f())
}

fn with_two_storage_locks<F, R>(source: &Storage, target: &Storage, f: F) -> Result<R>
where
    F: FnOnce() -> Result<R>,
{
    let source_dir = source
        .sessions_path
        .parent()
        .ok_or_else(|| anyhow!("source sessions path has no parent"))?
        .canonicalize()?;
    let target_dir = target
        .sessions_path
        .parent()
        .ok_or_else(|| anyhow!("target sessions path has no parent"))?
        .canonicalize()?;
    if source_dir == target_dir || paths_share_filesystem_identity(&source_dir, &target_dir)? {
        anyhow::bail!("source and target resolve to the same physical profile directory");
    }
    let (first, second) = if source_dir < target_dir {
        (source, target)
    } else {
        (target, source)
    };
    let first_dir = first.sessions_path.parent().unwrap();
    let second_dir = second.sessions_path.parent().unwrap();
    let _transition_flocks = acquire_transition_flocks_for_profile_dirs(&[first_dir, second_dir])?;
    let _first_mu = first
        .save_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _second_mu = second
        .save_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (first_file, first_path) = open_storage_lock_file(first_dir, STORAGE_LOCK_FILENAME)?;
    let (second_file, second_path) = open_storage_lock_file(second_dir, STORAGE_LOCK_FILENAME)?;
    if same_filesystem_identity(&first_file.metadata()?, &second_file.metadata()?) {
        anyhow::bail!("source and target resolve to the same physical storage lock");
    }
    let _first_flock = acquire_open_storage_flock(first_file, &first_path)?;
    let _second_flock = acquire_open_storage_flock(second_file, &second_path)?;
    f()
}

/// Apply the winner policy to one journal entry. Returns Ok(true) when the
/// entry was consumed (state repaired or already consistent) and Ok(false)
/// when it cannot be applied because a referenced store is missing or has
/// moved; those entries stay on disk and their duplicates surface as legacy.
fn repair_journal_entry(
    entry: &super::move_journal::MoveJournalEntry,
    storages: &[(&str, &Storage)],
    journal_path: &Path,
) -> Result<bool> {
    repair_journal_entry_with_sync(entry, storages, journal_path, sync_parent_directory)
}

fn repair_journal_entry_with_sync<S>(
    entry: &super::move_journal::MoveJournalEntry,
    storages: &[(&str, &Storage)],
    journal_path: &Path,
    mut sync: S,
) -> Result<bool>
where
    S: FnMut(&Path) -> Result<()>,
{
    let source_storage =
        match resolve_journal_store(&entry.source_profile, &entry.source_sessions_path, storages) {
            Some(storage) => storage,
            None => return Ok(false),
        };
    let target_storage =
        match resolve_journal_store(&entry.target_profile, &entry.target_sessions_path, storages) {
            Some(storage) => storage,
            None => return Ok(false),
        };

    if let Some(reason) = validate_recovery_journal(entry, source_storage, target_storage)? {
        mark_unusable_journal_entry(journal_path);
        tracing::error!(
            target: "session.store",
            path = %journal_path.display(),
            reason = %reason,
            "move journal entry is semantically invalid; duplicates stay surfaced"
        );
        return Ok(false);
    }

    // Freshness gate: a losing store modified well after the journal was
    // written means the user edited it since the crash; arbitrating on the
    // journal would discard those edits. Legit residuals are written within
    // seconds of record, so a slack separates them from real edits.
    for storage in [source_storage, target_storage] {
        let mtime = file_mtime_epoch_ms(storage.sessions_path()).unwrap_or_default();
        if mtime.saturating_sub(entry.created_at_epoch_ms) > MOVE_JOURNAL_MTIME_SLACK_MS {
            // Permanent: mtimes only grow relative to created_at, so this
            // entry can never become applicable again. Blacklist it like the
            // other permanent insufficiency causes to avoid tick spam.
            mark_unusable_journal_entry(journal_path);
            tracing::warn!(
                target: "session.store",
                path = %journal_path.display(),
                ids = %entry.ids.join(","),
                "store was modified after the move journal was written; entry is permanently insufficient evidence and stays surfaced"
            );
            return Ok(false);
        }
    }

    // App-global identity lock first, then sorted title/lifecycle locks, then the
    // per-profile storage flocks taken inside `Storage::update`.
    let _identity_lock = acquire_session_identity_lock()?;
    let mut ids_sorted = entry.ids.clone();
    ids_sorted.sort();
    ids_sorted.dedup();
    let mut guards = Vec::with_capacity(ids_sorted.len() * 2);
    for id in &ids_sorted {
        guards.push(acquire_session_title_lock(id)?);
    }
    let source_scope = source_storage
        .sessions_path()
        .parent()
        .unwrap()
        .canonicalize()?;
    let target_scope = target_storage
        .sessions_path()
        .parent()
        .unwrap()
        .canonicalize()?;
    for id in &ids_sorted {
        guards.push(source_storage.acquire_instance_lifecycle_lock(id)?);
        if source_scope != target_scope {
            guards.push(target_storage.acquire_instance_lifecycle_lock(id)?);
        }
    }

    with_two_storage_locks(source_storage, target_storage, || {
        let (source_instances, _source_groups) = source_storage.load_with_groups()?;
        let (target_instances, _) = target_storage.load_with_groups()?;
        let plan = crate::session::GroupMovePlan {
            source_path: entry.group_move_source_path.clone(),
            target_path: entry.group_move_target_path.clone(),
            move_subtree: entry.group_move_subtree,
        };
        // Preserve duplicate evidence instead of auto-arbitrating an ambiguous move.
        if entry.ids.iter().any(|id| {
            source_instances.iter().filter(|row| &row.id == id).count() > 1
                || target_instances.iter().filter(|row| &row.id == id).count() > 1
        }) {
            return Ok(false);
        }
        let source_losers: Vec<String> = entry
            .ids
            .iter()
            .filter(|id| {
                target_instances.iter().any(|row| &row.id == *id)
                    && source_instances.iter().any(|row| &row.id == *id)
            })
            .cloned()
            .collect();
        if source_losers.is_empty() {
            sync_repaired_profile_durably(source_storage, &mut sync)?;
            super::move_journal::consume(journal_path)?;
            return Ok(true);
        }

        source_storage.update_under_lock(ReadPolicy::Recover, |instances, groups| {
            if !target_still_holds(target_storage.sessions_path(), &source_losers)? {
                anyhow::bail!(
                    "target copies vanished while the repair was starting; leaving the journal for a retry"
                );
            }
            backup_before_repair(source_storage.sessions_path())?;
            backup_before_repair(&source_storage.sessions_path().with_file_name("groups.json"))?;
            instances.retain(|row| !source_losers.contains(&row.id));
            let winners: Vec<crate::session::Instance> = instances
                .iter()
                .filter(|row| entry.ids.contains(&row.id))
                .cloned()
                .collect();
            reconcile_groups_after_repair(instances, groups, &winners, &plan);
            Ok(())
        })?;
        sync_repaired_profile_durably(source_storage, &mut sync)?;
        #[cfg(test)]
        test_crash_point("profile-repair-source-written");
        super::move_journal::consume(journal_path)?;
        Ok(true)
    })
}

fn sync_repaired_profile_durably<S>(storage: &Storage, mut sync: S) -> Result<()>
where
    S: FnMut(&Path) -> Result<()>,
{
    // The two files normally share a profile directory, but supported symlinks may resolve
    // them into different directories.
    sync(storage.sessions_path()).context("repaired sessions directory was not made durable")?;
    sync(&storage.sessions_path().with_file_name("groups.json"))
        .context("repaired groups directory was not made durable")
}

/// True when the target sessions file currently holds every loser id.
/// Deliberately lock-free: it runs inside the source profile's update closure
/// and only narrows the race window; the identity/title/lifecycle locks held
/// by the caller already exclude every lifecycle-mutating surface.
fn target_still_holds(target_sessions_path: &Path, losers: &[String]) -> Result<bool> {
    // Skip malformed rows without discarding valid profile entries.
    let content = match fs::read_to_string(target_sessions_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("failed re-reading target sessions during repair"),
    };
    let rows: Vec<serde_json::Value> = serde_json::from_str(&content)
        .context("failed parsing target sessions during repair re-check")?;
    let held: Vec<String> = rows
        .iter()
        .filter_map(|row| {
            <Instance as serde::Deserialize>::deserialize(row)
                .ok()
                .map(|instance| instance.id)
        })
        .collect();
    Ok(losers
        .iter()
        .all(|loser| held.iter().any(|row_id| row_id == loser)))
}

/// Resolve one journal-recorded profile only when the loaded store still
/// names the same sessions file (including symlink aliases).
fn resolve_journal_store<'a>(
    profile: &str,
    recorded_path: &Path,
    storages: &'a [(&str, &'a Storage)],
) -> Option<&'a Storage> {
    let storage = storages
        .iter()
        .find(|(name, _)| *name == profile)
        .map(|(_, storage)| *storage)?;
    if storage.sessions_path() == recorded_path {
        return Some(storage);
    }
    // Tolerate symlinked or differently-spelled paths when they still resolve
    // to the same physical file.
    match (
        recorded_path.canonicalize(),
        storage.sessions_path().canonicalize(),
    ) {
        (Ok(recorded), Ok(live)) if recorded == live => Some(storage),
        _ => None,
    }
}

/// Ring budget per marker, counting the copy the call just made.
const BACKUPS_TO_KEEP: usize = 3;
const _: () = assert!(
    BACKUPS_TO_KEEP > 1,
    "a ring must hold a copy and its predecessor"
);

/// Marker of the copies the move-journal repair takes. Renaming it would
/// orphan every `.pre-recovery-` already on disk, which no longer counts as a
/// copy to keep or to prune.
const REPAIR_BACKUP_MARKER: &str = ".pre-recovery-";

/// Marker of the copies a retype migration takes. A downgrade is served from
/// these and from nothing else, so they keep a ring of their own: a repair's
/// own copies are interchangeable with each other, these are not.
const MIGRATION_BACKUP_MARKER: &str = ".pre-migration-";

/// Back up a file the move-journal repair is about to rewrite. `Err` means no
/// durable copy landed, and the caller is mid-repair, so it must stop. A `path`
/// holding nothing to copy is not a failure: the repair backs up a
/// `groups.json` that many profiles never had. Backups are durably written
/// before old entries are pruned.
fn backup_before_repair(path: &Path) -> Result<()> {
    let Some(backup) = backup_beside(path, REPAIR_BACKUP_MARKER)? else {
        return Ok(());
    };
    sync_parent_directory(&backup)
        .with_context(|| format!("backup {} was not made durable", backup.display()))
}

/// Back up a file a retype migration is about to rewrite, so a build that
/// predates the new shape still has bytes it can read. `Err` means no copy
/// landed, and the migration chooses the rewrite anyway rather than leave the
/// data half-migrated. A copy that landed without its directory entry made
/// durable is logged rather than returned, for the same reason. Nothing at
/// `path` is not a failure either: there is no rewrite to protect.
pub(crate) fn backup_before_migration(path: &Path) -> Result<()> {
    let Some(backup) = backup_beside(path, MIGRATION_BACKUP_MARKER)? else {
        return Ok(());
    };
    if let Err(error) = sync_parent_directory(&backup)
        .with_context(|| format!("backup {} was not made durable", backup.display()))
    {
        tracing::warn!(target: "session.store", %error, path = %backup.display(), "migration backup not synced into its directory");
    }
    Ok(())
}

/// Write one copy beside `path` under `marker`, then prune the set that was
/// there before, never the copy just made. `None` means `path` held nothing to
/// copy.
fn backup_beside(path: &Path, marker: &str) -> Result<Option<PathBuf>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).context(format!("failed reading {} for backup", path.display()))
        }
    };
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("a file to back up needs a name: {}", path.display()))?;
    let backups = backups_beside(path, marker)
        .with_context(|| format!("failed listing backups beside {}", path.display()))?;
    // Above every sibling while the stamp space leaves room, so a copy taken in
    // the same millisecond as the last one cannot land on it. Only `u128::MAX`
    // leaves no room above; the search then takes a free stamp at the clock,
    // which sorts below that sibling.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let newest = backups.last().map_or(0, |(stamp, _)| *stamp);
    let mut stamp = now.max(newest.saturating_add(1));
    if stamp <= newest {
        stamp = now;
        // n entries can cover the n candidates now..now+n, so the next one is
        // free, unless the counter saturates and stops making progress.
        for _ in 0..backups.len() {
            if !backups.iter().any(|(taken, _)| *taken == stamp) {
                break;
            }
            let Some(next) = stamp.checked_add(1) else {
                return Err(anyhow!("recovery backup stamp space exhausted"));
            };
            stamp = next;
        }
    }
    // Not `atomic_write_verified`: that resolves the name first, so a link
    // planted at it between the scan and the write sends the copy outside the
    // profile directory. This renames inside the directory it already opened.
    let mut name = file_name.to_os_string();
    name.push(format!("{marker}{stamp}"));
    let backup = path.with_file_name(&name);
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("a file to back up needs a parent: {}", path.display()))?;
    replace_file_no_follow_as(
        parent,
        Path::new(&name),
        &bytes,
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )?;
    // The copy is on disk, so what remains only tidies the siblings. A prune
    // that cannot run is worth a line, not a failed backup.
    if let Err(error) = prune_backups_beside(path, &backups, sync_resolved_parent_directory) {
        tracing::warn!(target: "session.store", %error, path = %path.display(), "backups not pruned");
    }
    Ok(Some(backup))
}

/// The timestamped backups `backup_beside` would write beside `path`, oldest
/// first. Entries that are not regular files stay in: their name must stay
/// unchoosable, and the prune skips what it cannot remove.
fn backups_beside(path: &Path, marker: &str) -> Result<Vec<(u128, PathBuf)>> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("a file to back up needs a parent: {}", path.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("a file to back up needs a name: {}", path.display()))?;
    // Matched on the raw bytes the writer will use, so a non-UTF-8 name scans
    // the copies it actually made instead of silently finding none.
    let mut prefix = file_name.to_os_string();
    prefix.push(marker);
    let mut backups: Vec<(u128, PathBuf)> = fs::read_dir(parent)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter_map(|candidate| {
            let name = candidate.file_name()?;
            let stamp = name
                .as_encoded_bytes()
                .strip_prefix(prefix.as_encoded_bytes())?;
            let timestamp = std::str::from_utf8(stamp).ok()?.parse::<u128>().ok()?;
            Some((timestamp, candidate))
        })
        .collect();
    backups.sort_by_key(|(timestamp, _)| *timestamp);
    Ok(backups)
}

/// Drop the oldest of `backups` that do not fit [`BACKUPS_TO_KEEP`] counting
/// the copy the caller is about to make, which is why `backups` must be the
/// pre-write scan. An entry that cannot be removed spends one of those slots
/// and is stepped over, so the loop stays bounded; the directory then holds
/// one file more per entry it could not remove.
fn prune_backups_beside<S>(path: &Path, backups: &[(u128, PathBuf)], mut sync: S) -> Result<()>
where
    S: FnMut(&Path) -> Result<()>,
{
    let mut remaining = backups.len();
    let mut pruned = 0usize;
    for (_, oldest) in backups {
        if remaining < BACKUPS_TO_KEEP {
            break;
        }
        remaining -= 1;
        match fs::remove_file(oldest) {
            Ok(()) => pruned += 1,
            Err(error) => {
                tracing::warn!(target: "session.store", %error, path = %oldest.display(), "old backup not pruned")
            }
        }
    }
    if pruned > 0 {
        // A migration ring's oldest copy is the one a downgrade is served from,
        // and a repair ring's is the one it is not, so name the ring rather than
        // claim a reason: nothing else in the app reports that a prune happened.
        tracing::info!(target: "session.store", pruned, path = %path.display(), "old backups pruned");
    }
    // Backup files are lexical siblings of path even when path itself is a symlink.
    sync(path).context("backup pruning was not made durable")
}

#[cfg(test)]
fn repair_backups(path: &Path) -> Result<Vec<(u128, PathBuf)>> {
    backups_beside(path, REPAIR_BACKUP_MARKER)
}

#[cfg(test)]
pub(crate) fn migration_backups(path: &Path) -> Result<Vec<(u128, PathBuf)>> {
    backups_beside(path, MIGRATION_BACKUP_MARKER)
}

/// Keep the repaired profile's groups sidecar consistent with what an
/// uninterrupted `apply_group_move` would have left on disk: explicit group
/// rows attributable to the move are dropped when their members left, except
/// that a non-subtree move keeps the moved-path row alive while an explicit
/// child row survives (apply_group_move's own rule); winning rows' groups are
/// materialized and the sidecar is re-treeed through GroupTree so ancestor
/// chains and metadata match.
/// Attributable follows `apply_group_move`'s own matching: the moved path
/// itself always, descendants only for a subtree move.
fn reconcile_groups_after_repair(
    instances: &[Instance],
    groups: &mut Vec<Group>,
    winners: &[Instance],
    plan: &crate::session::GroupMovePlan,
) {
    let source_prefix = format!("{}/", plan.source_path);
    let attributable = |path: &str| {
        !plan.source_path.is_empty()
            && (path == plan.source_path || (plan.move_subtree && path.starts_with(&source_prefix)))
    };
    let has_member = |path: &str| {
        instances
            .iter()
            .any(|instance| group_path_covers(path, &instance.group_path))
    };
    // A surviving child keeps its explicit parent.
    let existing_paths: Vec<String> = groups.iter().map(|group| group.path.clone()).collect();
    let has_explicit_descendant = |path: &str| {
        let prefix = format!("{path}/");
        existing_paths
            .iter()
            .any(|candidate| candidate.starts_with(&prefix))
    };
    groups.retain(|group| {
        !attributable(&group.path)
            || has_member(&group.path)
            || (!plan.move_subtree && has_explicit_descendant(&group.path))
    });
    for winner in winners {
        if winner.group_path.is_empty() {
            continue;
        }
        let leaf = winner
            .group_path
            .rsplit('/')
            .next()
            .unwrap_or(&winner.group_path);
        if !groups.iter().any(|group| group.path == winner.group_path) {
            groups.push(Group::new(leaf, &winner.group_path));
        }
    }
    // Same final re-tree `apply_group_move` performs, so the durable sidecar
    // carries the full explicit ancestor chain with preserved metadata.
    *groups = super::GroupTree::new_with_groups(instances, groups).get_all_groups();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_watch::{FileMatcher, FileWatchService, WatchSpec};
    use crate::session::test_support::{isolate_app_dir_at, AppDirGuard};
    use crate::session::GroupTree;
    use serial_test::serial;
    use tempfile::tempdir;

    #[test]
    fn deferred_release_backoff_is_bounded_and_plain_release_does_not_retry() {
        for (retry, expected) in [(true, &[1, 2, 4, 8, 16, 32][..]), (false, &[][..])] {
            let mut waits = Vec::new();
            let mut attempts = 0;
            let result = retry_deferred_lifecycle_release(
                retry,
                || {
                    attempts += 1;
                    anyhow::bail!("probe failed")
                },
                |delay| waits.push(delay.as_secs()),
            );
            assert_eq!(result.unwrap_err().to_string(), "probe failed");
            assert_eq!(attempts, expected.len() + 1);
            assert_eq!(waits, expected);
        }
    }

    /// Freezes the reader clock one timestamp tick ahead.
    fn settle(cache: &mut SessionsFileCache) {
        cache.clock = Some(cache.now() + SessionsFileCache::TIMESTAMP_TICK);
    }

    /// Returns once the filesystem clock has passed `path`'s ctime, so a later
    /// edit gets a distinct ctime even on coarse timestamps.
    fn await_ctime_tick(path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let ctime = |metadata: fs::Metadata| (metadata.ctime(), metadata.ctime_nsec());
        let before = ctime(fs::metadata(path)?);
        let probe = path.with_extension("tick");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while {
            fs::write(&probe, b"")?;
            ctime(fs::metadata(&probe)?) <= before
        } {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "filesystem clock did not advance"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        fs::remove_file(probe)?;
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn sessions_file_cache_waits_a_timestamp_tick_after_first_seeing_a_stamp() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("racy")?;
        storage.update(|rows, _| {
            rows.push(Instance::new("first", "/repo"));
            Ok(())
        })?;
        let mut cache = SessionsFileCache {
            clock: Some(std::time::Instant::now()),
            ..Default::default()
        };
        storage.load_complete_with_groups_cached(&mut cache)?;
        storage.load_complete_with_groups_cached(&mut cache)?;
        assert_eq!(
            cache.reads, 2,
            "a same-size rewrite can share the first sighting's timestamp tick"
        );
        assert!(cache.entry.is_none());
        settle(&mut cache);
        storage.load_complete_with_groups_cached(&mut cache)?;
        storage.load_complete_with_groups_cached(&mut cache)?;
        assert_eq!(cache.reads, 3, "settled files can skip reads and parsing");
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn sessions_file_cache_never_caches_an_absent_file() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("absent")?;
        let path = storage.sessions_path().to_path_buf();
        if path.exists() {
            fs::remove_file(&path)?;
        }
        let transient = serde_json::to_vec(&vec![Instance::new("transient", "/repo")])?;
        let mut cache = SessionsFileCache::default();
        storage.load_complete_with_groups_cached(&mut cache)?;
        settle(&mut cache);
        // The file appears only while its rows are read.
        cache.around_read = Some(Box::new(move |before| {
            if before {
                fs::write(&path, &transient).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
        }));
        let (rows, _) = storage.load_complete_with_groups_cached(&mut cache)?;
        assert_eq!(rows[0].title, "transient");
        cache.around_read = None;
        settle(&mut cache);
        assert!(cache.entry.is_none());
        assert!(storage
            .load_complete_with_groups_cached(&mut cache)?
            .0
            .is_empty());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn sessions_file_cache_reuses_rows_and_detects_edits_replacements_and_removal() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("cached")?;
        let mut cache = SessionsFileCache::default();
        storage.update(|rows, _| {
            rows.push(Instance::new("first", "/repo"));
            Ok(())
        })?;
        storage.load_complete_with_groups_cached(&mut cache)?;
        settle(&mut cache);
        let (rows, _) = storage.load_complete_with_groups_cached(&mut cache)?;
        assert_eq!(rows[0].title, "first");
        assert_eq!(cache.reads, 2);
        storage.load_complete_with_groups_cached(&mut cache)?;
        assert_eq!(
            cache.reads, 2,
            "unchanged ticks must not read session contents"
        );

        let path = storage.sessions_path();
        let mtime = fs::metadata(path)?.modified()?;
        let mut edited = rows;
        edited[0].title = "other".into();
        await_ctime_tick(path)?;
        fs::write(path, serde_json::to_vec_pretty(&edited)?)?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_times(fs::FileTimes::new().set_modified(mtime))?;
        assert_eq!(
            storage.load_complete_with_groups_cached(&mut cache)?.0[0].title,
            "other"
        );
        assert_eq!(cache.reads, 3, "ctime detects an edit with restored mtime");

        edited[0].title = "third".into();
        let replacement = path.with_extension("replacement");
        fs::write(&replacement, serde_json::to_vec_pretty(&edited)?)?;
        fs::File::options()
            .write(true)
            .open(&replacement)?
            .set_times(fs::FileTimes::new().set_modified(mtime))?;
        fs::rename(replacement, path)?;
        assert_eq!(
            storage.load_complete_with_groups_cached(&mut cache)?.0[0].title,
            "third"
        );
        assert_eq!(
            cache.reads, 4,
            "atomic replacements invalidate equal-size, equal-mtime rows"
        );

        settle(&mut cache);
        storage.load_complete_with_groups_cached(&mut cache)?;
        fs::write(
            path.with_file_name("groups.json"),
            serde_json::to_vec(&vec![Group::new("fresh", "fresh")])?,
        )?;
        let (_, groups) = storage.load_complete_with_groups_cached(&mut cache)?;
        assert_eq!(groups[0].name, "fresh");
        assert_eq!(
            cache.reads, 5,
            "groups refresh independently of session rows"
        );
        fs::remove_file(path)?;
        assert!(storage
            .load_complete_with_groups_cached(&mut cache)?
            .0
            .is_empty());
        assert_eq!(cache.reads, 6);
        fs::write(path, b"not json")?;
        settle(&mut cache);
        assert!(storage
            .load_complete_with_groups_cached(&mut cache)
            .is_err());
        settle(&mut cache);
        assert!(storage
            .load_complete_with_groups_cached(&mut cache)
            .is_err());
        assert_eq!(cache.reads, 8, "failed reads are retried");

        fs::write(path, br#"[{"invalid":"row"}]"#)?;
        let bound = Storage::open_unwatched("cached")?;
        assert!(bound.load_instances_readonly_cached(&mut cache)?.is_empty());
        settle(&mut cache);
        assert!(bound.load_instances_readonly_cached(&mut cache)?.is_empty());
        assert!(cache.entry.is_some());
        assert!(
            bound.load_complete_with_groups_cached(&mut cache).is_err(),
            "a best-effort read must not bypass strict validation"
        );
        Ok(())
    }

    #[test]
    #[serial]
    fn write_failure_is_scoped_to_path_across_handles_and_guards() -> Result<()> {
        let root = tempdir()?;
        let paths = [root.path().join("a"), root.path().join("b")];
        for path in &paths {
            fs::create_dir(path)?;
        }
        let stores = paths.map(|path| {
            Storage::new_for_test_path("failure-isolation", path.join("sessions.json"))
        });
        let write = |storage: &Storage| {
            storage.update(|rows, _| {
                rows.push(Instance::new("persisted", "/tmp"));
                Ok(())
            })
        };
        let first = stores[0].fail_writes_for_test();
        write(&stores[1])?;
        let peer =
            Storage::new_for_test_path("failure-isolation", stores[0].sessions_path().to_owned());
        std::thread::scope(|scope| {
            assert!(scope.spawn(|| write(&peer)).join().unwrap().is_err());
        });
        assert!(stores[0].load()?.is_empty());
        let nested = peer.fail_writes_for_test();
        let other = stores[1].fail_writes_for_test();
        drop(first);
        assert!(write(&peer).is_err());
        drop(nested);
        write(&peer)?;
        assert!(write(&stores[1]).is_err());
        drop(other);
        write(&stores[1])?;
        assert_eq!(stores[0].load()?[0].title, "persisted");
        assert_eq!(stores[1].load()?.len(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn native_input_refuses_contended_lifecycle_and_storage_locks() -> Result<()> {
        let temp = tempdir()?;
        let _home = setup_test_home(temp.path());
        let storage = Storage::open_reference("default")?;
        let row = Instance::new("native input", "/tmp");
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        let id = row.id;
        let native = Storage::open_reference("default")?.bind_native_input(&id)?;
        let lifecycle = storage.acquire_instance_lifecycle_lock(&id)?;
        let path = storage.sessions_path.parent().unwrap();
        let data = acquire_storage_flock(path, STORAGE_LOCK_FILENAME)?;
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = send.send(native.acquire_lifecycle_lock().err());
            let _ = send.send(native.load_complete().err());
        });
        let result = [
            receive.recv_timeout(std::time::Duration::from_secs(3)),
            receive.recv_timeout(std::time::Duration::from_secs(3)),
        ];
        drop((lifecycle, data));
        worker.join().expect("lock test worker exited");
        assert!(result[0].as_ref().is_ok_and(|e| e
            .as_ref()
            .is_some_and(|e| e.to_string().contains("lifecycle is busy"))));
        assert!(result[1].as_ref().is_ok_and(|e| e
            .as_ref()
            .is_some_and(|e| e.to_string().contains("storage read lock unavailable"))));
        Ok(())
    }

    #[test]
    #[serial]
    fn native_input_uses_the_bound_relative_parent_sessions_file() -> Result<()> {
        let temp = tempdir()?;
        let _home = setup_test_home(temp.path());
        let profile = super::super::get_profile_dir("relative-native-input")?;
        let shared = profile.parent().unwrap().join("shared");
        fs::create_dir(&shared)?;
        fs::write(shared.join("sessions.json"), b"[]")?;
        let link = profile.join("sessions.json");
        std::os::unix::fs::symlink("../shared/sessions.json", &link)?;
        let storage = Storage::open_reference("relative-native-input")?;
        let instance = Instance::new("native input", "/tmp");
        storage.update(|rows, _| {
            rows.push(instance.clone());
            Ok(())
        })?;
        let native = storage.bind_native_input(&instance.id)?;
        let (_, rows) = native.load_complete()?;
        assert_eq!(rows[0].id, instance.id);

        fs::write(shared.join("replacement.json"), b"[]")?;
        fs::remove_file(&link)?;
        std::os::unix::fs::symlink("../shared/replacement.json", &link)?;
        assert!(
            native.load_complete().is_err(),
            "old binding must reject the new target"
        );
        Ok(())
    }

    #[test]
    #[serial]
    fn bound_profile_commit_syncs_each_resolved_parent_before_success() -> Result<()> {
        struct ResetSyncFault;
        impl Drop for ResetSyncFault {
            fn drop(&mut self) {
                super::super::anchored_fs::FAIL_SYNC_ONCE.set(None);
            }
        }
        let _reset_sync_fault = ResetSyncFault;
        let temp = tempdir()?;
        let _home = setup_test_home(temp.path());
        let profile = super::super::get_profile_dir("sync-parents")?;
        let sessions_parent = temp.path().join("session-target");
        let groups_parent = temp.path().join("group-target");
        fs::create_dir_all(&sessions_parent)?;
        fs::create_dir_all(&groups_parent)?;
        fs::write(sessions_parent.join("sessions.json"), b"[]")?;
        fs::write(groups_parent.join("groups.json"), b"[]")?;
        std::os::unix::fs::symlink(
            sessions_parent.join("sessions.json"),
            profile.join("sessions.json"),
        )?;
        std::os::unix::fs::symlink(
            groups_parent.join("groups.json"),
            profile.join("groups.json"),
        )?;
        let storage = Storage::open_unwatched("sync-parents")?;
        super::super::anchored_fs::FAIL_SYNC_ONCE.set(Some(groups_parent.clone()));
        assert!(storage
            .update(|rows, groups| {
                rows.push(Instance::new("not yet", "/tmp"));
                groups.push(Group::new("group", "group"));
                Ok(())
            })
            .is_err());
        assert!(
            storage.load()?.is_empty(),
            "groups barrier precedes sessions replacement"
        );
        super::super::anchored_fs::FAIL_SYNC_ONCE.set(Some(sessions_parent));
        assert!(storage
            .update(|rows, _| {
                rows.push(Instance::new("applied but unconfirmed", "/tmp"));
                Ok(())
            })
            .is_err());
        assert_eq!(
            storage.load()?.len(),
            1,
            "rename applied before the failed parent barrier"
        );
        Ok(())
    }

    #[test]
    fn registry_read_keeps_validated_file_after_path_replacement() {
        let root = tempdir().unwrap();
        for name in ["sessions.json", "groups.json"] {
            let path = root.path().join(name);
            fs::write(&path, "original registry").unwrap();
            let file = open_regular_registry(&path).unwrap().unwrap();
            let replacement = path.with_extension("replacement");
            fs::write(&replacement, "replacement registry").unwrap();
            fs::rename(replacement, &path).unwrap();
            assert_eq!(
                read_registry_file(file).unwrap().as_deref(),
                Some("original registry")
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "replacement registry");
            fs::remove_file(&path).unwrap();
            assert!(read_nonempty(&path).unwrap().is_none());
            fs::write(
                &path, " 
	",
            )
            .unwrap();
            assert!(read_nonempty(&path).unwrap().is_none());
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            assert!(read_nonempty(&path).is_err());
        }
    }
    fn setup_test_home(temp: &std::path::Path) -> AppDirGuard {
        isolate_app_dir_at(temp)
    }

    /// A row resolves its agent against the profile it was loaded from, and
    /// that profile is never persisted, so both load paths must stamp it.
    #[tokio::test]
    #[serial]
    async fn load_stamps_the_profile_each_row_came_from() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let svc = FileWatchService::new().expect("live svc");
        for profile in ["stamp-alpha", "stamp-beta"] {
            Storage::new(profile, svc.clone())?.update(|instances, _groups| {
                let mut row = Instance::new(&format!("row in {profile}"), "/tmp/seed");
                row.agent_session_id = Some("conversation-uuid".to_string());
                *instances = vec![row];
                Ok(())
            })?;
        }

        let (loaded, groups) = Storage::new("stamp-beta", svc.clone())?.load_with_groups()?;
        assert!(
            groups.is_empty(),
            "the fixture writes no groups, so a group here would mean the test read the wrong rows"
        );
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].source_profile, "stamp-beta");
        assert_eq!(loaded[0].effective_profile(), "stamp-beta");

        let plain = Storage::new("stamp-alpha", svc)?.load()?;
        assert_eq!(plain[0].source_profile, "stamp-alpha");
        Ok(())
    }

    /// True when the effective uid is 0. Root bypasses the Unix DAC permission
    /// bits, so a test that injects a write failure by making a dir read-only
    /// cannot make the write fail and must skip rather than assert `is_err()`.
    #[cfg(unix)]
    fn running_as_root() -> bool {
        nix::unistd::geteuid().is_root()
    }

    fn parse_u64(s: &str) -> Result<u64> {
        Ok(s.trim().parse::<u64>()?)
    }

    fn serialize_u64(v: &u64) -> Result<String> {
        Ok(v.to_string())
    }

    #[test]
    #[serial_test::serial]
    fn reference_alias_is_readable_and_complete_snapshots_reject_retargeting() -> Result<()> {
        use std::os::unix::fs::symlink;
        let _guard = crate::session::test_support::isolate_app_dir();
        let original = Storage::new_unwatched("original")?;
        let replacement = Storage::new_unwatched("replacement")?;
        replacement.update(|rows, _| {
            rows.push(Instance::new("replacement row", "/tmp/replacement-row"));
            Ok(())
        })?;
        let row = Instance::new("retained row", "/tmp/retained-row");
        original.update(|rows, groups| {
            rows.push(row.clone());
            groups.push(Group::new("retained", "retained"));
            Ok(())
        })?;
        let alias = get_profile_dir_path("account")?;
        symlink(get_profile_dir_path("original")?, &alias)?;
        assert!(Storage::open_unwatched("account").is_err());
        let reference = Storage::open_reference("account")?;
        let (rows, groups) = reference.load_complete_with_groups()?;
        assert_eq!(rows[0].id, row.id);
        assert_eq!(groups[0].path, "retained");
        let original_bytes = fs::read(original.sessions_path())?;
        let replacement_bytes = fs::read(replacement.sessions_path())?;
        fs::remove_file(&alias)?;
        symlink(get_profile_dir_path("replacement")?, &alias)?;
        assert!(reference.load_complete_with_groups().is_err());
        assert!(reference
            .update_with_snapshot(|rows, _| {
                rows.clear();
                Ok(())
            })
            .is_err());
        assert_eq!(fs::read(original.sessions_path())?, original_bytes);
        assert_eq!(fs::read(replacement.sessions_path())?, replacement_bytes);
        Ok(())
    }

    #[test]
    fn locked_update_does_not_recreate_a_missing_parent() {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("removed-profile");
        assert!(LockedDataFile::open(&parent.join("counter.txt")).is_err());
        assert!(!parent.exists());
    }

    #[test]
    fn snapshot_rejects_a_profile_removed_after_open() -> Result<()> {
        let root = tempdir()?;
        let parent = root.path().join("removed-profile");
        fs::create_dir(&parent)?;
        let storage = Storage::new_for_test_path("removed-profile", parent.join("sessions.json"));
        fs::remove_dir(&parent)?;
        assert!(storage.load_complete_with_groups().is_err());
        assert!(storage.update_with_snapshot(|_, _| Ok(())).is_err());
        assert!(!parent.exists());
        Ok(())
    }

    #[test]
    fn snapshot_preserves_existing_file_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir()?;
        let sessions = root.path().join("sessions.json");
        let groups = root.path().join("groups.json");
        for path in [&sessions, &groups] {
            fs::write(path, b"[]")?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o640))?;
        }
        let storage = Storage::new_for_test_path("permissions", sessions.clone());
        storage.update_with_snapshot(|rows, groups| {
            rows.push(Instance::new("new", "/tmp/new"));
            groups.push(Group::new("group", "group"));
            Ok(())
        })?;
        for path in [sessions, groups] {
            assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o640);
        }
        Ok(())
    }

    #[test]
    fn snapshot_stays_bound_when_profile_is_replaced_during_commit() -> Result<()> {
        let root = tempdir()?;
        let parent = root.path().join("profile");
        let moved = root.path().join("moved");
        fs::create_dir(&parent)?;
        let storage = Storage::new_for_test_path("profile", parent.join("sessions.json"));
        storage.update(|rows, _| {
            rows.push(Instance::new("original", "/tmp/original"));
            Ok(())
        })?;
        let result = storage.update_with_snapshot(|rows, _| {
            rows[0].title = "committed".into();
            fs::rename(&parent, &moved)?;
            fs::create_dir(&parent)?;
            fs::write(parent.join("sessions.json"), b"[]")?;
            Ok(())
        });
        assert_eq!(fs::read(parent.join("sessions.json"))?, b"[]");
        assert!(result.is_err());
        let original: Vec<Instance> =
            serde_json::from_slice(&fs::read(moved.join("sessions.json"))?)?;
        assert_eq!(original[0].title, "committed");
        Ok(())
    }

    #[test]
    fn locked_update_stays_in_the_opened_directory() {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("profile");
        let renamed = tmp.path().join("renamed");
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("counter.txt"), "41").unwrap();
        let locked = LockedDataFile::open(&parent.join("counter.txt")).unwrap();
        fs::rename(&parent, &renamed).unwrap();
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("counter.txt"), "900").unwrap();
        locked
            .update(parse_u64, serialize_u64, |value| {
                *value += 1;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            fs::read_to_string(parent.join("counter.txt")).unwrap(),
            "900"
        );
        assert_eq!(
            fs::read_to_string(renamed.join("counter.txt")).unwrap(),
            "42"
        );
        fs::remove_dir_all(&renamed).unwrap();
        assert!(locked
            .update(parse_u64, serialize_u64, |value| {
                *value += 1;
                Ok::<_, anyhow::Error>(())
            })
            .is_err());
        assert!(!renamed.exists());
        assert_eq!(
            fs::read_to_string(parent.join("counter.txt")).unwrap(),
            "900"
        );
    }

    #[test]
    fn locked_update_missing_file_starts_from_default() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("counter.txt");
        let seen = LockedDataFile::open(&path)
            .unwrap()
            .update(parse_u64, serialize_u64, |v| {
                let seen = *v;
                *v += 1;
                Ok::<_, anyhow::Error>(seen)
            })
            .unwrap()
            .unwrap();
        assert_eq!(seen, (0, 1), "missing file must commit from T::default()");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1");
    }

    #[test]
    fn locked_update_round_trips_existing_content() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("counter.txt");
        std::fs::write(&path, "41").unwrap();
        LockedDataFile::open(&path)
            .unwrap()
            .update(parse_u64, serialize_u64, |v| {
                *v += 1;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "42");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "data file must land owner-only");
        }
    }

    #[test]
    fn locked_update_concurrent_writers_lose_no_updates() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("counter.txt");
        const THREADS: usize = 4;
        const INCREMENTS: usize = 25;

        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..INCREMENTS {
                    LockedDataFile::open(&path)
                        .unwrap()
                        .update(parse_u64, serialize_u64, |v| {
                            *v += 1;
                            Ok::<_, anyhow::Error>(())
                        })
                        .unwrap()
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            (THREADS * INCREMENTS).to_string(),
            "every increment must land; the sidecar flock serializes read-modify-write"
        );
    }

    /// Every write goes through the symlink to the target. Users symlink
    /// `config.toml` and friends into a dotfiles repo, and a `rename(2)` over
    /// the link would swap it for a regular file, silently desyncing the
    /// dotfile tree (#2784, #3186).
    #[cfg(unix)]
    #[test]
    fn atomic_write_follows_symlinks() {
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("real-config.toml");
        std::fs::write(&target, "old").unwrap();
        let link = tmp.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        atomic_write(&link, b"new").unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink must survive; a rename over it would desync dotfile setups"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");

        // A dangling link materialises the target, not a regular file at the
        // link path: a fresh install can symlink config.toml before it exists.
        let missing = tmp.path().join("not-yet.toml");
        let dangling = tmp.path().join("dangling.toml");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        atomic_write(&dangling, b"seeded").unwrap();
        assert_eq!(std::fs::read_to_string(&missing).unwrap(), "seeded");
        assert!(std::fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// A pre-existing file's non-default mode survives the write: `atomic_write`
    /// copies the destination's permissions onto the temp file before the
    /// rename, so a 0o644 file stays 0o644 rather than reverting to
    /// `NamedTempFile`'s 0o600 default.
    ///
    /// The dual half of the contract, that a failure inside `set_permissions`
    /// leaves the destination unreplaced, is deliberately not exercised here:
    /// `set_permissions` on a freshly created temp file we own has no reachable
    /// failure mode without a fault-injection seam, so that guarantee rests on
    /// the ordering in the code (every fallible step precedes `persist`) rather
    /// than on a test.
    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("perms.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        atomic_write(&path, b"new").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644,
            "a pre-existing non-default mode must survive the rename"
        );
    }

    /// The mirror of `atomic_write_follows_symlinks`, for the paths AoE writes
    /// inside a sandbox bind: a link planted there by a container process must
    /// be replaced, never written through, and a swapped parent directory must
    /// fail the write rather than redirect it out of the bind.
    #[cfg(unix)]
    #[test]
    fn replace_file_no_follow_refuses_planted_links() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bind");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(root.join("agent/extensions")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("host-secret");
        fs::write(&secret, "untouched").unwrap();
        let rel = Path::new("agent/extensions/extension.js");

        // A link at the destination is replaced, not followed.
        std::os::unix::fs::symlink(&secret, root.join(rel)).unwrap();
        replace_file_no_follow(&root, rel, b"payload").unwrap();
        assert_eq!(fs::read_to_string(&secret).unwrap(), "untouched");
        assert_eq!(fs::read_to_string(root.join(rel)).unwrap(), "payload");
        assert!(!fs::symlink_metadata(root.join(rel))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::metadata(root.join(rel)).unwrap().permissions().mode() & 0o777,
            0o644,
            "the container reader may not be the uid that owns the bind"
        );

        // A parent swapped for a link fails the walk, leaving the target dir
        // untouched: nothing is written outside the bind root.
        fs::remove_dir_all(root.join("agent")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("agent")).unwrap();
        let err = replace_file_no_follow(&root, rel, b"payload").unwrap_err();
        assert!(
            !outside.join("extensions").exists(),
            "a swapped ancestor must not be traversed: {err:#}"
        );

        // And nothing is left behind for a concurrent writer to collide with.
        fs::remove_file(root.join("agent")).unwrap();
        let leftovers: Vec<_> = fs::read_dir(root.join("agent/extensions"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .filter(|name| name != "extension.js")
            .collect();
        assert!(leftovers.is_empty(), "stray temp files: {leftovers:?}");
    }

    /// The read half of the same contract: whatever a container plants at the
    /// name, the bytes AoE merges come from a regular file it opened
    /// `O_NOFOLLOW` below the bind root, or from nothing at all. The
    /// substitution the fix closes is a swap between the type check and the
    /// open, so the check runs on the descriptor the read uses and there is no
    /// second resolution of the pathname to redirect.
    #[cfg(unix)]
    #[test]
    fn read_file_no_follow_reads_only_regular_files_below_root() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("bind");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(root.join("agent")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("host-secret");
        fs::write(&secret, "host-only").unwrap();

        let rel = Path::new("agent/config.json");
        assert_eq!(read_file_no_follow(&root, rel).unwrap(), None, "missing");
        assert_eq!(
            read_file_no_follow(&tmp.path().join("no-such-bind"), rel).unwrap(),
            None,
            "missing root"
        );

        fs::write(root.join(rel), "inside").unwrap();
        assert_eq!(
            read_file_no_follow(&root, rel).unwrap().as_deref(),
            Some("inside")
        );

        // A link planted at the name reads as absent, not as its target.
        fs::remove_file(root.join(rel)).unwrap();
        std::os::unix::fs::symlink(&secret, root.join(rel)).unwrap();
        assert_eq!(
            read_file_no_follow(&root, rel).unwrap(),
            None,
            "planted link"
        );

        // So does anything else that is not a regular file. The fifo also
        // pins that the open does not park waiting for a writer.
        fs::remove_file(root.join(rel)).unwrap();
        nix::unistd::mkfifo(
            &root.join(rel),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        assert_eq!(read_file_no_follow(&root, rel).unwrap(), None, "fifo");
        fs::remove_file(root.join(rel)).unwrap();
        fs::create_dir(root.join(rel)).unwrap();
        assert_eq!(read_file_no_follow(&root, rel).unwrap(), None, "directory");

        // A parent swapped for a link fails the walk rather than resolving
        // out of the bind, even though the entry it points at is a plain file.
        fs::write(outside.join("config.json"), "host-only").unwrap();
        fs::remove_dir_all(root.join("agent")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("agent")).unwrap();
        assert_eq!(
            read_file_no_follow(&root, rel).unwrap(),
            None,
            "linked parent"
        );

        assert!(
            read_file_no_follow(&root, Path::new("../outside/host-secret")).is_err(),
            "a path that leaves the anchor is rejected"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_file_no_follow_does_not_open_entry_swapped_after_inspection() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path, "original").unwrap();

        let content = read_file_no_follow_impl(tmp.path(), Path::new("config.json"), || {
            fs::remove_file(&path).unwrap();
            nix::unistd::mkfifo(&path, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        })
        .unwrap();
        assert_eq!(content.as_deref(), Some(b"original".as_slice()));

        let writer = nix::fcntl::open(
            &path,
            nix::fcntl::OFlag::O_WRONLY | nix::fcntl::OFlag::O_NONBLOCK,
            nix::sys::stat::Mode::empty(),
        );
        assert_eq!(writer.unwrap_err(), nix::errno::Errno::ENXIO, "no reader");
    }

    #[cfg(unix)]
    #[test]
    fn locked_update_preserves_symlinks() {
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("real-counter.txt");
        std::fs::write(&target, "41").unwrap();
        let link = tmp.path().join("counter.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        LockedDataFile::open(&link)
            .unwrap()
            .update(parse_u64, serialize_u64, |v| {
                *v += 1;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap()
            .unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink must survive; a rename over it would desync dotfile setups"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "42");
    }

    #[test]
    fn locked_update_failed_mutation_leaves_file_untouched() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("counter.txt");
        std::fs::write(&path, "41").unwrap();

        let inner = LockedDataFile::open(&path)
            .unwrap()
            .update(parse_u64, serialize_u64, |v| {
                *v += 1;
                Err::<(), _>(anyhow!("validation failed after mutating"))
            })
            .unwrap();

        assert!(inner.is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "41",
            "a failed mutation must not persist half-applied state"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_symlink_chain_returns_path_when_missing() {
        let tmp = tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist.json");
        assert_eq!(resolve_symlink_chain(&missing).unwrap(), missing);
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_symlink_chain_returns_path_when_regular_file() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("regular.json");
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(resolve_symlink_chain(&path).unwrap(), path);
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_symlink_chain_follows_multi_hop_chain() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("target.json");
        std::fs::write(&target, b"x").unwrap();
        let mid = tmp.path().join("mid.json");
        symlink(&target, &mid).unwrap();
        let top = tmp.path().join("top.json");
        symlink("mid.json", &top).unwrap();
        assert_eq!(resolve_symlink_chain(&top).unwrap(), target);
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_symlink_chain_detects_loop() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        symlink(&b, &a).unwrap();
        symlink(&a, &b).unwrap();
        let err = resolve_symlink_chain(&a).unwrap_err().to_string();
        assert!(err.contains("too deep"), "got: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_symlink_chain_dangling_returns_target_path() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let missing = tmp.path().join("missing.json");
        let link = tmp.path().join("link.json");
        symlink(&missing, &link).unwrap();
        assert_eq!(resolve_symlink_chain(&link).unwrap(), missing);
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_symlink_chain_resolves_at_max_depth() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("target.json");
        std::fs::write(&target, b"x").unwrap();
        let mut prev = target.clone();
        for i in (0..32).rev() {
            let link = tmp.path().join(format!("link_{}.json", i));
            symlink(&prev, &link).unwrap();
            prev = link;
        }
        assert_eq!(resolve_symlink_chain(&prev).unwrap(), target);
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_symlink_chain_rejects_over_max_depth() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("target.json");
        std::fs::write(&target, b"x").unwrap();
        let mut prev = target.clone();
        for i in (0..33).rev() {
            let link = tmp.path().join(format!("link_{}.json", i));
            symlink(&prev, &link).unwrap();
            prev = link;
        }
        let err = resolve_symlink_chain(&prev).unwrap_err().to_string();
        assert!(err.contains("too deep"), "got: {err}");
    }

    fn seed_storage_rows(storage: &Storage, instances: &[Instance]) -> Result<()> {
        storage.update(|rows, groups| {
            *rows = instances.to_vec();
            *groups = GroupTree::new_with_groups(instances, &[]).get_all_groups();
            Ok(())
        })
    }

    #[test]
    #[serial]
    fn storage_round_trips_sessions_and_groups() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-profile")?;
        let peer = Storage::new_unwatched("profile-beta")?;
        seed_storage_rows(&peer, &[Instance::new("peer sentinel", "/repo/peer")])?;
        let groups_path = storage.sessions_path.with_file_name("groups.json");

        assert!(storage.load()?.is_empty(), "missing file loads empty");
        fs::create_dir_all(storage.sessions_path.parent().unwrap())?;
        for blank in ["", "   \n  \t  "] {
            fs::write(&storage.sessions_path, blank)?;
            assert!(storage.load()?.is_empty());
        }
        fs::write(&storage.sessions_path, "{ invalid json }")?;
        assert!(storage.load().is_err());

        // `update` reads before it writes, so clear the corrupt file first.
        fs::write(&storage.sessions_path, "[]")?;
        seed_storage_rows(&storage, &[])?;
        assert_eq!(fs::read_to_string(&storage.sessions_path)?.trim(), "[]");

        let mut instance = Instance::new("Test Project", "/home/user/project");
        instance.tool = "opencode".to_string();
        instance.command = "opencode --config test".to_string();
        instance.group_path = "work/clients".to_string();
        for i in 0..5 {
            let second = Instance::new(&format!("iter{i}"), "/tmp/test");
            seed_storage_rows(&storage, &[instance.clone(), second])?;
        }
        let loaded = storage.load()?;
        assert_eq!(loaded.len(), 2);
        let first = &loaded[0];
        assert_eq!(
            (
                &*first.title,
                &*first.project_path,
                &*first.tool,
                &*first.command
            ),
            (
                "Test Project",
                "/home/user/project",
                "opencode",
                "opencode --config test"
            )
        );
        assert_eq!(first.group_path, "work/clients");
        assert_eq!(loaded[1].title, "iter4");
        let entries: Vec<_> = fs::read_dir(storage.sessions_path.parent().unwrap())?
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            entries.iter().all(|e| !e.contains(".tmp")),
            "atomic_write leaked temp files: {entries:?}"
        );

        assert!(entries.iter().any(|entry| entry == "sessions.json"));
        let (instances, groups) = storage.load_with_groups()?;
        assert_eq!(instances.len(), 2);
        assert_eq!(instances[0].group_path, "work/clients");
        assert!(groups.iter().any(|group| group.path == "work/clients"));

        fs::write(&groups_path, "   ")?;
        let (instances, groups) = storage.load_with_groups()?;
        assert_eq!(instances.len(), 2);
        assert!(groups.is_empty());

        fs::remove_file(&groups_path)?;
        let (instances, groups) = storage.load_with_groups()?;
        assert_eq!(instances.len(), 2);
        assert!(groups.is_empty());

        storage.update(|_, groups| {
            groups.push(Group::new("projects", "work/projects"));
            Ok(())
        })?;
        let (_, groups) = storage.load_with_groups()?;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "projects");
        assert_eq!(groups[0].path, "work/projects");
        assert_eq!(peer.load()?[0].title, "peer sentinel");
        Ok(())
    }

    #[test]
    #[serial]
    fn test_open_unwatched_errors_on_unknown_profile_without_creating_dir() {
        let temp = tempdir().unwrap();
        let guard = setup_test_home(temp.path());
        let profile_dir = guard.path().join("profiles").join("ghost");
        assert!(!profile_dir.exists());

        let result = Storage::open_unwatched("ghost");
        let err = match result {
            Ok(_) => panic!("unknown profile must error"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("does not exist"), "got: {err}");
        assert!(
            !profile_dir.exists(),
            "open_unwatched must not create profiles/<name>/ as a side effect",
        );
    }

    #[test]
    #[serial]
    fn test_open_unwatched_succeeds_for_created_profile() {
        let temp = tempdir().unwrap();
        let _guard = setup_test_home(temp.path());
        crate::session::create_profile("known").unwrap();

        let storage = Storage::open_unwatched("known").expect("known profile must open");
        assert_eq!(storage.profile(), "known");
    }

    #[test]
    #[serial]
    fn test_load_skips_corrupt_row_and_quarantines() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-profile")?;

        // [ valid, malformed, valid ]: the malformed row is an object that
        // is missing `Instance`'s required `id`/`project_path` fields.
        let valid = [
            Instance::new("alpha", "/tmp/alpha"),
            Instance::new("beta", "/tmp/beta"),
        ];
        let mut rows: Vec<serde_json::Value> = valid
            .iter()
            .map(|i| serde_json::to_value(i).unwrap())
            .collect();
        rows.insert(1, serde_json::json!({ "title": "corrupt-no-id" }));

        fs::create_dir_all(storage.sessions_path.parent().unwrap())?;
        fs::write(&storage.sessions_path, serde_json::to_vec_pretty(&rows)?)?;

        let load_with_filter = |filter: &str| -> Result<(Vec<Instance>, String)> {
            let output = tempfile::NamedTempFile::new()?;
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_env_filter(filter)
                .with_writer(output.reopen()?)
                .finish();
            let loaded = tracing::subscriber::with_default(subscriber, || storage.load())?;
            Ok((loaded, fs::read_to_string(output.path())?))
        };
        let (loaded, logs) = load_with_filter("agent_of_empires=off,session.store=warn")?;
        assert!(logs.contains("skipping corrupt stored row"));
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].title, "alpha");
        assert_eq!(loaded[1].title, "beta");

        let quarantine = storage
            .sessions_path
            .with_file_name("sessions.corrupt.jsonl");
        assert!(quarantine.exists(), "quarantine sidecar should be created");
        let q = fs::read_to_string(&quarantine)?;
        assert_eq!(q.lines().count(), 1, "exactly one row quarantined");
        assert!(q.contains("corrupt-no-id"), "malformed row is preserved");

        // The sidecar can echo tokens carried in `Instance.command`, so it
        // must be written 0o600 like `sessions.json`, not umask-default 0o644.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&quarantine)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "quarantine sidecar must be owner-only");
        }

        // A second read-only load must not duplicate the row: load() runs on
        // refresh paths that never rewrite sessions.json, so the sidecar is
        // overwritten with the current corrupt set rather than appended to.
        let (again, logs) = load_with_filter("agent_of_empires=off,session.store=off")?;
        assert_eq!(again.len(), 2);
        assert!(!logs.contains("skipping corrupt stored row"));
        let q = fs::read_to_string(&quarantine)?;
        assert_eq!(q.lines().count(), 1, "repeated load must not duplicate");

        Ok(())
    }

    #[test]
    fn retained_handoff_policy_does_not_depend_on_row_label() -> Result<()> {
        for handoff in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!({"id": "retained"})),
        ] {
            let root = tempdir()?;
            let path = root.path().join("sessions.json");
            let storage = Storage::new_for_test_path("corrupt-row-policy", path.clone());
            let healthy = Instance::new("healthy", "/tmp/healthy");
            let mut corrupt = serde_json::to_value(Instance::new("corrupt", "/tmp/corrupt"))?;
            corrupt["title"] = serde_json::json!(17);
            let retained = handoff.as_ref().is_some_and(|value| !value.is_null());
            if let Some(handoff) = handoff {
                corrupt["terminal_handoff"] = handoff;
            }
            let bytes = serde_json::to_vec(&serde_json::json!([healthy, corrupt]))?;
            fs::write(&path, &bytes)?;
            let result: Result<Vec<Instance>> = storage.load_rows(
                &path,
                ReadPolicy::Recover,
                "record",
                None,
                |_| Ok(()),
                Storage::on_corrupt_session,
            );
            let quarantine = path.with_file_name("records.corrupt.jsonl");
            if retained {
                let error = result.unwrap_err();
                assert!(error.chain().any(|cause| cause.is::<serde_json::Error>()));
                assert!(!quarantine.exists());
            } else {
                let titles: Vec<_> = result?.into_iter().map(|row| row.title).collect();
                assert_eq!(titles, vec!["healthy"]);
                let preserved: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&quarantine)?)?;
                assert_eq!(preserved, corrupt);
            }
            assert_eq!(fs::read(&path)?, bytes);
        }
        Ok(())
    }

    #[test]
    #[serial]
    fn test_load_top_level_corruption_still_errors() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-profile")?;

        fs::create_dir_all(storage.sessions_path.parent().unwrap())?;
        let quarantine = storage
            .sessions_path
            .with_file_name("sessions.corrupt.jsonl");

        // Both forms of top-level corruption must surface as Err and never be
        // masked by the per-row fallthrough: valid JSON of the wrong shape (an
        // object, not an array) and syntactically invalid JSON (a torn write).
        for bad in [&b"{}"[..], &b"{ this is not valid json ]"[..]] {
            fs::write(&storage.sessions_path, bad)?;
            assert!(
                storage.load().is_err(),
                "top-level corruption should still surface as Err"
            );
            assert!(
                !quarantine.exists(),
                "no quarantine file for top-level corruption"
            );
        }

        Ok(())
    }

    #[test]
    #[serial]
    fn test_storage_new_with_empty_profile_bootstraps() -> Result<()> {
        // On a fresh install with no profiles, an empty profile argument
        // resolves through `resolve_default_profile`, which bootstraps the
        // first profile. The name is "main", never the magic "default".
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage = Storage::new_unwatched("")?;
        assert_eq!(storage.profile(), "main");
        Ok(())
    }

    #[test]
    #[serial]
    fn test_storage_new_with_empty_profile_uses_existing() -> Result<()> {
        // When profiles already exist, an empty profile argument resolves to
        // the first one (sorted), not a hard-coded name.
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        get_profile_dir("work")?;
        get_profile_dir("personal")?;

        let storage = Storage::new_unwatched("")?;
        assert_eq!(storage.profile(), "personal");
        Ok(())
    }

    #[test]
    #[serial]
    fn test_storage_new_with_empty_profile_honors_config() -> Result<()> {
        // An explicitly configured default_profile wins over the first-found
        // directory.
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        get_profile_dir("work")?;
        get_profile_dir("personal")?;
        super::super::config::update_config(|config| {
            config.default_profile = "work".to_string();
        })?;

        let storage = Storage::new_unwatched("")?;
        assert_eq!(storage.profile(), "work");
        Ok(())
    }

    #[test]
    #[serial]
    fn test_load_with_groups_skips_corrupt_row_and_quarantines() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage = Storage::new_unwatched("test-groups-corrupt-row")?;
        fs::create_dir_all(storage.sessions_path.parent().unwrap())?;
        let expected_instances = [Instance::new("session", "/tmp/session")];
        fs::write(
            &storage.sessions_path,
            serde_json::to_vec_pretty(&expected_instances)?,
        )?;

        let groups_path = storage.sessions_path.with_file_name("groups.json");
        let valid = [
            Group::new("alpha", "work/alpha"),
            Group::new("beta", "work/beta"),
        ];
        let mut rows: Vec<serde_json::Value> = valid
            .iter()
            .map(|group| serde_json::to_value(group).unwrap())
            .collect();
        rows.insert(1, serde_json::json!({ "name": "corrupt-no-path" }));
        fs::write(&groups_path, serde_json::to_vec_pretty(&rows)?)?;

        let (instances, groups) = storage.load_with_groups()?;
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].title, "session");
        assert_eq!(instances[0].project_path, "/tmp/session");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "alpha");
        assert_eq!(groups[0].path, "work/alpha");
        assert_eq!(groups[1].name, "beta");
        assert_eq!(groups[1].path, "work/beta");

        let quarantine = storage.sessions_path.with_file_name("groups.corrupt.jsonl");
        assert!(quarantine.exists(), "quarantine sidecar should be created");
        let q = fs::read_to_string(&quarantine)?;
        assert_eq!(q.lines().count(), 1, "exactly one row quarantined");
        assert!(q.contains("corrupt-no-path"), "malformed row is preserved");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&quarantine)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "quarantine sidecar must be owner-only");
        }

        Ok(())
    }

    #[test]
    #[serial]
    fn test_load_with_groups_repeated_read_does_not_duplicate_quarantine() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage = Storage::new_unwatched("test-groups-corrupt-row-repeat")?;
        fs::create_dir_all(storage.sessions_path.parent().unwrap())?;
        fs::write(&storage.sessions_path, "[]")?;

        let groups_path = storage.sessions_path.with_file_name("groups.json");
        let rows = serde_json::json!([
            Group::new("alpha", "work/alpha"),
            { "name": "corrupt-no-path" },
            Group::new("beta", "work/beta")
        ]);
        fs::write(&groups_path, serde_json::to_vec_pretty(&rows)?)?;

        assert_eq!(storage.load_with_groups()?.1.len(), 2);
        let quarantine = storage.sessions_path.with_file_name("groups.corrupt.jsonl");
        let first = fs::read_to_string(&quarantine)?;

        assert_eq!(storage.load_with_groups()?.1.len(), 2);
        let second = fs::read_to_string(&quarantine)?;
        assert_eq!(second, first);
        assert_eq!(
            second.lines().count(),
            1,
            "repeated load must not duplicate"
        );

        Ok(())
    }

    #[test]
    #[serial]
    fn test_update_merges_quarantine_across_recoveries() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-quarantine-merge")?;
        let healthy = [
            Instance::new("alpha", "/tmp/alpha"),
            Instance::new("beta", "/tmp/beta"),
        ];
        seed_storage_rows(&storage, &healthy)?;
        let quarantine = storage
            .sessions_path
            .with_file_name("sessions.corrupt.jsonl");

        let inject = |corrupt: serde_json::Value| -> Result<()> {
            let mut rows: Vec<serde_json::Value> =
                serde_json::from_str(&fs::read_to_string(&storage.sessions_path)?)?;
            rows.push(corrupt);
            fs::write(&storage.sessions_path, serde_json::to_vec_pretty(&rows)?)?;
            Ok(())
        };
        let row_a = serde_json::json!({ "title": "corrupt-a" });
        let row_b = serde_json::json!({ "title": "corrupt-b" });
        let line = |row: &serde_json::Value| row.to_string();

        inject(row_a.clone())?;
        storage.update(|_, _| Ok(()))?;
        assert_eq!(
            fs::read_to_string(&quarantine)?,
            format!("{}\n", line(&row_a))
        );
        assert_eq!(storage.load()?.len(), healthy.len());

        inject(row_b.clone())?;
        storage.update(|_, _| Ok(()))?;
        let merged = fs::read_to_string(&quarantine)?;
        assert_eq!(
            merged.lines().collect::<Vec<_>>(),
            [line(&row_a), line(&row_b)],
            "earlier quarantined rows must survive a later recovery"
        );

        inject(row_b.clone())?;
        storage.update(|_, _| Ok(()))?;
        assert_eq!(fs::read_to_string(&quarantine)?, merged, "no duplicates");
        assert_eq!(storage.load()?.len(), healthy.len());

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn test_update_refuses_to_replace_store_when_quarantine_is_unreadable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-quarantine-unreadable")?;
        seed_storage_rows(&storage, &[Instance::new("alpha", "/tmp/alpha")])?;
        let quarantine = storage
            .sessions_path
            .with_file_name("sessions.corrupt.jsonl");
        fs::write(&quarantine, "{\"title\":\"earlier\"}\n")?;
        fs::set_permissions(&quarantine, fs::Permissions::from_mode(0o200))?;
        if fs::read(&quarantine).is_ok() {
            return Ok(()); // root ignores file modes
        }

        let mut rows: Vec<serde_json::Value> =
            serde_json::from_str(&fs::read_to_string(&storage.sessions_path)?)?;
        rows.push(serde_json::json!({ "title": "corrupt-new" }));
        fs::write(&storage.sessions_path, serde_json::to_vec_pretty(&rows)?)?;
        let before = fs::read(&storage.sessions_path)?;

        let result = storage.update(|_, _| Ok(()));
        fs::set_permissions(&quarantine, fs::Permissions::from_mode(0o600))?;

        assert!(result.is_err(), "update must fail closed");
        assert_eq!(fs::read(&storage.sessions_path)?, before);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn test_plain_reads_return_healthy_rows_when_quarantine_is_unreadable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-quarantine-plain-read")?;
        seed_storage_rows(&storage, &[Instance::new("alpha", "/tmp/alpha")])?;
        let quarantine = storage
            .sessions_path
            .with_file_name("sessions.corrupt.jsonl");
        fs::write(&quarantine, "{\"title\":\"earlier\"}\n")?;
        fs::set_permissions(&quarantine, fs::Permissions::from_mode(0o200))?;
        if fs::read(&quarantine).is_ok() {
            return Ok(()); // root ignores file modes
        }
        let mut rows: Vec<serde_json::Value> =
            serde_json::from_str(&fs::read_to_string(&storage.sessions_path)?)?;
        rows.push(serde_json::json!({ "title": "corrupt-new" }));
        fs::write(&storage.sessions_path, serde_json::to_vec_pretty(&rows)?)?;

        let loaded = storage.load();
        let bundle = storage.load_with_groups();
        fs::set_permissions(&quarantine, fs::Permissions::from_mode(0o600))?;

        assert_eq!(loaded?.len(), 1);
        assert_eq!(bundle?.0.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn test_update_fails_instead_of_blocking_on_fifo_quarantine() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-quarantine-fifo")?;
        seed_storage_rows(&storage, &[Instance::new("alpha", "/tmp/alpha")])?;
        nix::unistd::mkfifo(
            &storage
                .sessions_path
                .with_file_name("sessions.corrupt.jsonl"),
            nix::sys::stat::Mode::S_IRWXU,
        )?;
        let mut rows: Vec<serde_json::Value> =
            serde_json::from_str(&fs::read_to_string(&storage.sessions_path)?)?;
        rows.push(serde_json::json!({ "title": "corrupt-new" }));
        fs::write(&storage.sessions_path, serde_json::to_vec_pretty(&rows)?)?;

        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(storage.update(|_, _| Ok(())).is_err());
        });
        let failed = finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("update blocked on the FIFO");
        assert!(failed, "a FIFO sidecar must be refused");
        Ok(())
    }

    #[test]
    #[serial]
    fn test_load_with_groups_top_level_corruption_still_errors() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage = Storage::new_unwatched("test-groups-top-level-corrupt")?;
        fs::create_dir_all(storage.sessions_path.parent().unwrap())?;
        fs::write(&storage.sessions_path, "[]")?;

        let groups_path = storage.sessions_path.with_file_name("groups.json");
        let quarantine = storage.sessions_path.with_file_name("groups.corrupt.jsonl");
        for bad in [&b"{}"[..], &b"{ this is not valid json ]"[..]] {
            fs::write(&groups_path, bad)?;
            assert!(
                storage.load_with_groups().is_err(),
                "top-level corruption should still surface as Err"
            );
            assert!(
                !quarantine.exists(),
                "no quarantine file for top-level corruption"
            );
        }

        Ok(())
    }

    #[test]
    #[serial]
    fn workspace_ordering_round_trips_and_serializes_updates() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        assert!(load_workspace_ordering()?.order.is_empty());
        let path = workspace_ordering_path()?;
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, "   ")?;
        assert!(load_workspace_ordering()?.order.is_empty());

        let order = |items: &[&str]| WorkspaceOrdering {
            order: items.iter().map(|s| s.to_string()).collect(),
            repositories: Vec::new(),
        };
        let initial = order(&[
            "/repo/a::main",
            "/repo/b::feature/x",
            "/repo/c::__session__::abc123",
        ]);
        save_workspace_ordering(&initial)?;
        assert_eq!(load_workspace_ordering()?.order, initial.order);
        save_workspace_ordering(&order(&["b"]))?;
        assert_eq!(load_workspace_ordering()?.order, ["b"]);

        std::thread::scope(|scope| {
            for tid in 0..16 {
                scope.spawn(move || {
                    update_workspace_ordering(|ord| {
                        ord.order.push(format!("ws-{tid}"));
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        let loaded = load_workspace_ordering()?;
        assert_eq!(loaded.order.len(), 17);
        assert!((0..16).all(|tid| loaded.order.contains(&format!("ws-{tid}"))));
        Ok(())
    }

    #[test]
    #[serial]
    fn test_update_atomic_load_modify_save() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage = Storage::new_unwatched("test-update-roundtrip")?;
        storage.update(|i, g| {
            *i = [Instance::new("seed", "/tmp/seed")].to_vec();
            *g = GroupTree::new_with_groups(&[], &[]).get_all_groups();
            Ok(())
        })?;

        storage.update(|instances, _groups| {
            instances.push(Instance::new("added", "/tmp/added"));
            Ok(())
        })?;

        let loaded = storage.load()?;
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].title, "seed");
        assert_eq!(loaded[1].title, "added");
        Ok(())
    }

    #[test]
    #[serial]
    fn test_update_propagates_closure_error() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage = Storage::new_unwatched("test-update-err")?;
        let initial = vec![Instance::new("keep", "/tmp/keep")];
        storage.update(|i, g| {
            *i = initial.to_vec();
            *g = GroupTree::new_with_groups(&initial, &[]).get_all_groups();
            Ok(())
        })?;

        let result: Result<()> = storage.update(|instances, _| {
            instances.push(Instance::new("doomed", "/tmp/doomed"));
            Err(anyhow!("forced abort"))
        });
        assert!(result.is_err());

        let loaded = storage.load()?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "keep");
        Ok(())
    }

    #[test]
    #[serial]

    fn instance_lifecycle_lock_serializes_same_profile_and_instance() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let profile = "test-instance-lifecycle-lock";
        let instance_id = Instance::new("locked", "/tmp/locked").id;
        let storage = Storage::new_unwatched(profile)?;
        let first = storage.acquire_instance_lifecycle_lock(&instance_id)?;
        let (contended_tx, contended_rx) = std::sync::mpsc::channel();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _observer = observe_lock_contention_for_test(contended_tx);
                let peer = Storage::new_unwatched(profile).unwrap();
                let _second = peer.acquire_instance_lifecycle_lock(&instance_id).unwrap();
                acquired_tx.send(()).unwrap();
            });
            let contended = contended_rx.recv_timeout(Duration::from_secs(2));
            let entered_early = acquired_rx.try_recv().is_ok();
            drop(first);
            assert!(
                contended.is_ok(),
                "peer never demonstrated lifecycle lock contention"
            );
            assert!(!entered_early, "peer acquired before release");
            acquired_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("peer did not acquire lifecycle lock after release");
        });
        assert!(
            storage
                .acquire_instance_lifecycle_lock("../escape")
                .is_err(),
            "lock filename must reject an unsafe instance id"
        );
        Ok(())
    }

    #[test]
    #[serial]
    fn test_update_does_not_serialize_across_profiles() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage_a = Storage::new_unwatched("test-update-profile-a")?;
        let storage_b = Storage::new_unwatched("test-update-profile-b")?;
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (overlap_tx, overlap_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let storage_a = &storage_a;
            let storage_b = &storage_b;
            let a = scope.spawn(move || {
                storage_a.update(|instances, _| {
                    entered_tx.send(()).unwrap();
                    let overlap = overlap_rx.recv_timeout(Duration::from_secs(2));
                    instances.push(Instance::new("a1", "/tmp/a1"));
                    overlap.context("profile B must enter while profile A owns its update locks")
                })
            });
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let b = scope.spawn(move || {
                storage_b.update(|instances, _| {
                    let _ = overlap_tx.send(());
                    instances.push(Instance::new("b1", "/tmp/b1"));
                    Ok(())
                })
            });
            a.join().unwrap()?;
            b.join().unwrap()?;
            Ok::<_, anyhow::Error>(())
        })?;
        assert_eq!(storage_a.load()?[0].title, "a1");
        assert_eq!(storage_b.load()?[0].title, "b1");
        Ok(())
    }

    #[test]
    #[serial]
    fn test_update_takes_same_lock_across_threads() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-commit-lock")?;
        for layer in ["mutex", "flock"] {
            let mutex = (layer == "mutex").then(|| storage.save_lock.lock().unwrap());
            let flock = if layer == "flock" {
                Some(acquire_storage_flock(
                    storage.sessions_path.parent().unwrap(),
                    STORAGE_LOCK_FILENAME,
                )?)
            } else {
                None
            };
            let (contended_tx, contended_rx) = std::sync::mpsc::channel();
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                let _observer = observe_lock_contention_for_test(contended_tx);
                Storage::new_unwatched("test-commit-lock")
                    .unwrap()
                    .update(|instances, _| {
                        entered_tx.send(()).unwrap();
                        *instances = vec![Instance::new(layer, "/tmp/committed")];
                        Ok(())
                    })
                    .unwrap();
            });
            let contended = contended_rx.recv_timeout(Duration::from_secs(2));
            let entered_early = entered_rx.try_recv().is_ok();
            drop(mutex);
            drop(flock);
            writer.join().unwrap();
            assert!(
                contended.is_ok(),
                "{layer}: writer never demonstrated contention"
            );
            assert!(
                !entered_early,
                "{layer}: mutation entered before lock release"
            );
            assert_eq!(storage.load()?[0].title, layer);
        }
        Ok(())
    }

    #[test]
    #[serial]
    fn update_error_leaves_both_files_untouched() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let storage = Storage::new_unwatched("test-update-err")?;
        storage.update(|i, g| {
            *i = vec![Instance::new("seed", "/tmp/seed")];
            g.push(Group::new("seed-group", "work/seed"));
            Ok(())
        })?;
        let groups_path = storage.sessions_path.with_file_name("groups.json");
        let before = (fs::read(&storage.sessions_path)?, fs::read(&groups_path)?);

        let outcome: Result<()> = storage.update(|instances, groups| {
            instances.push(Instance::new("doomed", "/tmp/doomed"));
            groups.push(Group::new("doomed-group", "doomed/path"));
            Err(anyhow!("forced abort"))
        });
        assert!(outcome.is_err());
        assert_eq!(
            (fs::read(&storage.sessions_path)?, fs::read(&groups_path)?),
            before
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn test_update_write_failure_emits_no_notify() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if running_as_root() {
            eprintln!(
                "test_update_write_failure_emits_no_notify: skipping (running as root; \
                 uid 0 bypasses the read-only dir bit, so the write cannot be made to fail)"
            );
            return Ok(());
        }

        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let _watch_env = crate::session::test_support::EnvGuard::unset(&["AOE_FILE_WATCH"]);
        let svc = FileWatchService::new().expect("live svc");
        let storage = Storage::new("test-update-no-notify", svc.clone())?;
        storage.update(|instances, _groups| {
            *instances = vec![Instance::new("seed", "/tmp/seed")];
            Ok(())
        })?;

        let profile_dir = get_profile_dir("test-update-no-notify")?;
        let sessions_path = profile_dir.join("sessions.json");
        let groups_path = profile_dir.join("groups.json");
        let (mut sessions_rx, _sessions_h) = svc
            .subscribe_channel(
                WatchSpec {
                    dir: profile_dir.clone(),
                    matcher: FileMatcher::Exact(sessions_path),
                    debounce: None,
                },
                128,
            )
            .expect("subscribe sessions");
        let (mut groups_rx, _groups_h) = svc
            .subscribe_channel(
                WatchSpec {
                    dir: profile_dir.clone(),
                    matcher: FileMatcher::Exact(groups_path),
                    debounce: None,
                },
                128,
            )
            .expect("subscribe groups");

        storage.update(|instances, groups| {
            instances.push(Instance::new("published", "/tmp/published"));
            groups.push(Group::new("published", "published"));
            Ok(())
        })?;
        tokio::time::timeout(
            Duration::from_secs(2),
            crate::file_watch::test_support::dispatch_barrier(&svc),
        )
        .await?;
        for rx in [&mut sessions_rx, &mut groups_rx] {
            let mut local = false;
            loop {
                match rx.try_recv() {
                    Ok(event) => local |= event.source == crate::file_watch::EventSource::Local,
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        panic!("live dispatcher closed")
                    }
                }
            }
            assert!(
                local,
                "successful write must positively witness local delivery"
            );
        }

        let original_mode = fs::metadata(&profile_dir)?.permissions().mode();
        let mut readonly = fs::metadata(&profile_dir)?.permissions();
        readonly.set_mode(0o500);
        fs::set_permissions(&profile_dir, readonly)?;

        let update_res = storage.update(|instances, groups| {
            instances.push(Instance::new("late", "/tmp/late"));
            groups.push(Group::new("late-group", "/tmp/late-group"));
            Ok(())
        });

        let mut restore = fs::metadata(&profile_dir)?.permissions();
        restore.set_mode(original_mode);
        fs::set_permissions(&profile_dir, restore)?;

        assert!(update_res.is_err(), "write failure must surface as Err");
        assert_eq!(
            storage.load()?.len(),
            2,
            "a failed write leaves disk unchanged"
        );

        tokio::time::timeout(
            Duration::from_secs(2),
            crate::file_watch::test_support::dispatch_barrier(&svc),
        )
        .await?;
        for rx in [&mut sessions_rx, &mut groups_rx] {
            loop {
                match rx.try_recv() {
                    Ok(event) => assert_ne!(
                        event.source,
                        crate::file_watch::EventSource::Local,
                        "failed write emitted a successful-write notification"
                    ),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        panic!("live dispatcher closed")
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    #[serial]
    fn test_update_skips_groups_write_when_groups_unchanged() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage = Storage::new_unwatched("test-skip-groups-write")?;
        let seed_instances = [Instance::new("seed", "/tmp/seed")];
        storage.update(|i, g| {
            *i = seed_instances.to_vec();
            g.push(Group::new("seed-group", "seed-group"));
            Ok(())
        })?;

        let groups_path = storage.sessions_path.with_file_name("groups.json");
        let sentinel = std::time::UNIX_EPOCH + Duration::from_secs(946_684_800);
        fs::File::options()
            .write(true)
            .open(&groups_path)?
            .set_times(fs::FileTimes::new().set_modified(sentinel))?;
        let groups_mtime_before = fs::metadata(&groups_path)?.modified()?;

        storage.update(|instances, _groups| {
            instances.push(Instance::new("added", "/tmp/added"));
            Ok(())
        })?;

        let groups_mtime_after = fs::metadata(&groups_path)?.modified()?;
        assert_eq!(
            groups_mtime_before, groups_mtime_after,
            "groups.json should not be rewritten when closure does not mutate groups"
        );
        Ok(())
    }

    #[test]
    #[serial]
    fn test_update_rewrites_groups_when_changed() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage = Storage::new_unwatched("test-rewrite-groups")?;
        let seed_instances = [Instance::new("seed", "/tmp/seed")];
        storage.update(|i, g| {
            *i = seed_instances.to_vec();
            g.push(Group::new("seed-group", "seed-group"));
            Ok(())
        })?;

        storage.update(|_instances, groups| {
            groups.push(Group::new("new-group", "work/new-group"));
            Ok(())
        })?;

        let (_, groups) = storage.load_with_groups()?;
        assert_eq!(
            groups
                .iter()
                .map(|group| group.path.as_str())
                .collect::<Vec<_>>(),
            vec!["seed-group", "work/new-group"]
        );
        Ok(())
    }

    #[test]
    #[serial]
    fn test_save_lock_registry_recovers_from_poison() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        let storage_outer = Storage::new_unwatched("test-poison-recovery")?;
        let _ = std::thread::spawn(move || {
            let _ = storage_outer.update(|_instances, _groups| -> Result<()> {
                panic!("forced poison");
            });
        })
        .join();

        let storage_after = Storage::new_unwatched("test-poison-recovery")?;
        storage_after.update(|instances, _groups| {
            instances.push(Instance::new("after-poison", "/tmp/after"));
            Ok(())
        })?;

        let loaded = storage_after.load()?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "after-poison");
        Ok(())
    }

    #[test]
    fn profile_batch_move_rejects_collision_and_merges_fresh_source() -> Result<()> {
        let temp = tempdir()?;
        let source_dir = temp.path().join("source");
        let target_dir = temp.path().join("target");
        std::fs::create_dir_all(&source_dir)?;
        std::fs::create_dir_all(&target_dir)?;
        let source = Storage::new_for_test_path("move-source", source_dir.join("sessions.json"));
        let target = Storage::new_for_test_path("move-target", target_dir.join("sessions.json"));
        let mut first = Instance::new("first", "/repo/first");
        first.source_profile = "move-source".to_string();
        let mut second = Instance::new("second", "/repo/second");
        second.source_profile = "move-source".to_string();
        source.update(|instances, _groups| {
            *instances = vec![first.clone(), second.clone()];
            Ok(())
        })?;
        let owner = Instance::new("second", "/repo/second/");
        target.update(|instances, _groups| {
            instances.push(owner);
            Ok(())
        })?;

        let mut first_after = first.clone();
        first_after.group_path = "moved".to_string();
        let mut second_after = second.clone();
        second_after.group_path = "moved".to_string();
        let changes = [
            (first.clone(), first_after.clone()),
            (second.clone(), second_after.clone()),
        ];
        let group_move = GroupMovePlan::subtree("", "moved");
        let rejected = source
            .move_instances_to_inner(
                &target,
                &changes,
                MoveTransactionPlan {
                    profile: ProfileMovePlan {
                        group_move: &group_move,
                        merge_complete_post: false,
                        account_swap: false,
                    },
                    transition: None,
                },
                |existing, candidates| {
                    if candidates.iter().any(|candidate| {
                        existing.iter().any(|row| {
                            row.title == candidate.title
                                && row.project_path.trim_end_matches('/')
                                    == candidate.project_path.trim_end_matches('/')
                        })
                    }) {
                        return Err(anyhow!("duplicate"));
                    }
                    Ok(())
                },
                |_| Ok(()),
                sync_resolved_parent_directory,
            )
            .map(|commit| commit.target.0);
        assert!(rejected.is_err());
        assert_eq!(source.load()?.len(), 2);
        assert_eq!(target.load()?.len(), 1);

        target.update(|instances, _groups| {
            instances.clear();
            Ok(())
        })?;
        source.update(|instances, _groups| {
            instances
                .iter_mut()
                .find(|instance| instance.id == first.id)
                .unwrap()
                .unread = true;
            Ok(())
        })?;
        let moved = source
            .move_instances_to_inner(
                &target,
                &changes,
                MoveTransactionPlan {
                    profile: ProfileMovePlan {
                        group_move: &group_move,
                        merge_complete_post: false,
                        account_swap: false,
                    },
                    transition: None,
                },
                |_existing, _candidates| Ok(()),
                |_| Ok(()),
                sync_resolved_parent_directory,
            )
            .map(|commit| commit.target.0)?;
        assert_eq!(moved.len(), 2);
        let moved_first = moved
            .iter()
            .find(|instance| instance.id == first.id)
            .unwrap();
        assert!(moved_first.unread, "fresh peer field must survive");
        assert_eq!(moved_first.group_path, "moved");
        assert!(source.load()?.is_empty());
        assert_eq!(target.load()?.len(), 2);
        Ok(())
    }

    #[test]
    fn profile_move_runs_external_effect_only_after_locked_target_validation() -> Result<()> {
        let temp = tempdir()?;
        let source_dir = temp.path().join("source-effect");
        let target_dir = temp.path().join("target-effect");
        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&target_dir)?;
        let source = Storage::new_for_test_path("effect-source", source_dir.join("sessions.json"));
        let target = Storage::new_for_test_path("effect-target", target_dir.join("sessions.json"));
        let before = Instance::new("collision", "/repo/collision");
        source.update(|instances, _groups| {
            instances.push(before.clone());
            Ok(())
        })?;
        target.update(|instances, _groups| {
            instances.push(Instance::new("collision", "/repo/collision/"));
            Ok(())
        })?;
        let effect_ran = std::cell::Cell::new(false);

        let result = source.move_instances_to_inner(
            &target,
            &[((before).clone(), (before).clone())],
            MoveTransactionPlan {
                profile: ProfileMovePlan {
                    group_move: &GroupMovePlan::single(&before.group_path, &before.group_path),
                    merge_complete_post: true,
                    account_swap: false,
                },
                transition: None,
            },
            |existing, candidates| {
                (|instances: &[Instance], candidate: &Instance| {
                    if instances.iter().any(|row| {
                        row.title == candidate.title
                            && row.project_path.trim_end_matches('/')
                                == candidate.project_path.trim_end_matches('/')
                    }) {
                        return Err(anyhow!("duplicate"));
                    }
                    Ok(())
                })(existing, &candidates[0])
            },
            |_| {
                effect_ran.set(true);
                Ok(())
            },
            sync_resolved_parent_directory,
        );

        assert!(result.is_err());
        assert!(!effect_ran.get());
        assert_eq!(source.load()?.len(), 1);
        assert_eq!(target.load()?.len(), 1);
        Ok(())
    }

    #[test]
    fn profile_move_transfers_explicit_empty_group_metadata() -> Result<()> {
        let temp = tempdir()?;
        let source_dir = temp.path().join("source-empty-group");
        let target_dir = temp.path().join("target-empty-group");
        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&target_dir)?;
        let source = Storage::new_for_test_path("empty-source", source_dir.join("sessions.json"));
        let target = Storage::new_for_test_path("empty-target", target_dir.join("sessions.json"));
        source.update(|_instances, groups| {
            let mut group = Group::new("empty", "empty");
            group.collapsed = true;
            group.archived_at = Some(crate::time::Timestamp::now());
            groups.push(group);
            Ok(())
        })?;
        target.update(|_instances, _groups| Ok(()))?;

        let moved = source
            .move_instances_to_inner(
                &target,
                &[],
                MoveTransactionPlan {
                    profile: ProfileMovePlan {
                        group_move: &GroupMovePlan::subtree("empty", "renamed"),
                        merge_complete_post: false,
                        account_swap: false,
                    },
                    transition: None,
                },
                |_existing, candidates| {
                    assert!(candidates.is_empty());
                    Ok(())
                },
                |_| Ok(()),
                sync_resolved_parent_directory,
            )
            .map(|commit| commit.target.0)?;

        assert!(moved.is_empty());
        assert!(source
            .load_with_groups()?
            .1
            .iter()
            .all(|group| group.path != "empty"));
        let target_group = target
            .load_with_groups()?
            .1
            .into_iter()
            .find(|group| group.path == "renamed")
            .expect("explicit empty group metadata transferred");
        assert!(target_group.collapsed);
        assert!(target_group.archived_at.is_some());
        Ok(())
    }

    #[test]
    fn profile_move_rejects_changed_group_metadata() -> Result<()> {
        for fault in ["removed source", "explicit target", "implicit target"] {
            let temp = tempdir()?;
            let source_dir = temp.path().join("source");
            let target_dir = temp.path().join("target");
            fs::create_dir_all(&source_dir)?;
            fs::create_dir_all(&target_dir)?;
            let source = Storage::new_for_test_path("source", source_dir.join("sessions.json"));
            let target = Storage::new_for_test_path("target", target_dir.join("sessions.json"));
            source.update(|_, groups| {
                groups.push(Group::new("empty", "empty"));
                Ok(())
            })?;
            target.update(|_, groups| {
                groups.push(Group::new("peer", "peer"));
                Ok(())
            })?;
            let plan = GroupMovePlan::subtree("empty", "renamed");
            match fault {
                "removed source" => source.update(|_, groups| {
                    groups.clear();
                    Ok(())
                })?,
                "explicit target" => target.update(|_, groups| {
                    groups.push(Group::new("renamed", "renamed"));
                    Ok(())
                })?,
                _ => target.update(|rows, _| {
                    let mut row = Instance::new("peer", "/repo/peer");
                    row.group_path = "renamed/child".into();
                    rows.push(row);
                    Ok(())
                })?,
            }
            let paths = [
                source.sessions_path().to_path_buf(),
                source_dir.join("groups.json"),
                target.sessions_path().to_path_buf(),
                target_dir.join("groups.json"),
            ];
            let before = paths
                .iter()
                .map(fs::read)
                .collect::<std::io::Result<Vec<_>>>()?;
            let result = source
                .move_instances_to_inner(
                    &target,
                    &[],
                    MoveTransactionPlan {
                        profile: ProfileMovePlan {
                            group_move: &plan,
                            merge_complete_post: false,
                            account_swap: false,
                        },
                        transition: None,
                    },
                    |_, _| Ok(()),
                    |_| Ok(()),
                    sync_resolved_parent_directory,
                )
                .map(|commit| commit.target.0);
            assert!(result.is_err(), "accepted {fault}");
            for (path, bytes) in paths.iter().zip(before) {
                assert_eq!(fs::read(path)?, bytes, "changed {}", path.display());
            }
        }
        Ok(())
    }

    #[test]
    fn profile_group_move_rejects_fresh_unplanned_member() -> Result<()> {
        let temp = tempdir()?;
        let source_dir = temp.path().join("source-members");
        let target_dir = temp.path().join("target-members");
        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&target_dir)?;
        let source = Storage::new_for_test_path("member-source", source_dir.join("sessions.json"));
        let target = Storage::new_for_test_path("member-target", target_dir.join("sessions.json"));
        let mut before = Instance::new("snapshot", "/repo/snapshot");
        before.group_path = "team".to_string();
        let mut after = before.clone();
        after.group_path = "moved".to_string();
        source.update(|instances, groups| {
            instances.push(before.clone());
            groups.push(Group::new("team", "team"));
            Ok(())
        })?;
        target.update(|_instances, _groups| Ok(()))?;

        source.update(|instances, _groups| {
            let mut concurrent = Instance::new("concurrent", "/repo/concurrent");
            concurrent.group_path = "team/new".to_string();
            instances.push(concurrent);
            Ok(())
        })?;
        let error = source
            .move_instances_to_inner(
                &target,
                &[(before, after)],
                MoveTransactionPlan {
                    profile: ProfileMovePlan {
                        group_move: &GroupMovePlan::subtree("team", "moved"),
                        merge_complete_post: false,
                        account_swap: false,
                    },
                    transition: None,
                },
                |_existing, _candidates| Ok(()),
                |_| Ok(()),
                sync_resolved_parent_directory,
            )
            .map(|commit| commit.target.0)
            .expect_err("fresh subtree membership must be revalidated under lock");

        assert!(error.to_string().contains("group membership changed"));
        let (source_rows, source_groups) = source.load_with_groups()?;
        assert_eq!(source_rows.len(), 2);
        assert!(source_groups.iter().any(|group| group.path == "team"));
        assert!(target.load()?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn profile_move_syncs_resolved_symlink_target_parent() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempdir()?;
        let source_dir = temp.path().join("source-symlink");
        let target_dir = temp.path().join("target-symlink");
        let resolved_sessions_dir = temp.path().join("resolved-sessions");
        let resolved_groups_dir = temp.path().join("resolved-groups");
        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&target_dir)?;
        fs::create_dir_all(&resolved_sessions_dir)?;
        fs::create_dir_all(&resolved_groups_dir)?;
        let source = Storage::new_for_test_path("symlink-source", source_dir.join("sessions.json"));
        let target_link = target_dir.join("sessions.json");
        let target_groups_link = target_dir.join("groups.json");
        let resolved_sessions = resolved_sessions_dir.join("sessions.json");
        let resolved_groups = resolved_groups_dir.join("groups.json");
        fs::write(&resolved_sessions, b"[]")?;
        fs::write(&resolved_groups, b"[]")?;
        symlink(&resolved_sessions, &target_link)?;
        symlink(&resolved_groups, &target_groups_link)?;
        let target = Storage::new_for_test_path("symlink-target", target_link);
        let mut before = Instance::new("session", "/repo/session");
        before.source_profile = "symlink-source".to_string();
        before.group_path = "work".to_string();
        source.update(|instances, groups| {
            instances.push(before.clone());
            groups.push(Group::new("work", "work"));
            Ok(())
        })?;

        let result = source.move_instances_to_inner(
            &target,
            &[(before.clone(), before.clone())],
            MoveTransactionPlan {
                profile: ProfileMovePlan {
                    group_move: &GroupMovePlan::single("work", "work"),
                    merge_complete_post: true,
                    account_swap: false,
                },
                transition: None,
            },
            |_existing, _candidates| Ok(()),
            |_| Ok(()),
            {
                let mut synced = Vec::new();
                move |path| {
                    synced.push(path.to_path_buf());
                    if path == resolved_sessions {
                        assert_eq!(
                            synced,
                            vec![resolved_groups.clone(), resolved_sessions.clone()]
                        );
                        Err(anyhow!("forced resolved-directory sync failure"))
                    } else {
                        assert_eq!(path, resolved_groups);
                        Ok(())
                    }
                }
            },
        );

        assert!(result.is_err());
        assert_eq!(source.load()?.len(), 1);
        assert_eq!(target.load()?.len(), 1);
        Ok(())
    }

    #[test]
    fn profile_move_keeps_source_when_target_directory_sync_fails() -> Result<()> {
        let temp = tempdir()?;
        let source_dir = temp.path().join("source");
        let target_dir = temp.path().join("target");
        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&target_dir)?;
        let source = Storage::new_for_test_path("sync-source", source_dir.join("sessions.json"));
        let target = Storage::new_for_test_path("sync-target", target_dir.join("sessions.json"));
        let mut before = Instance::new("session", "/repo/session");
        before.source_profile = "sync-source".to_string();
        before.group_path = "work".to_string();
        source.update(|instances, groups| {
            instances.push(before.clone());
            groups.push(Group::new("work", "work"));
            Ok(())
        })?;
        target.update(|_instances, _groups| Ok(()))?;
        let after = before.clone();
        let plan = GroupMovePlan::single("work", "work");

        let result = source.move_instances_to_inner(
            &target,
            &[(before.clone(), after)],
            MoveTransactionPlan {
                profile: ProfileMovePlan {
                    group_move: &plan,
                    merge_complete_post: true,
                    account_swap: false,
                },
                transition: None,
            },
            |_existing, _candidates| Ok(()),
            |_| Ok(()),
            |_path| Err(anyhow!("forced target directory sync failure")),
        );
        assert!(result.is_err());
        let (source_rows, source_groups) = source.load_with_groups()?;
        assert_eq!(source_rows.len(), 1, "source row must remain durable");
        assert!(source_groups.iter().any(|group| group.path == "work"));
        let (target_rows, target_groups) = target.load_with_groups()?;
        assert_eq!(
            target_rows.len(),
            1,
            "the durable target copy is retained for recovery"
        );
        assert!(target_groups.iter().any(|group| group.path == "work"));
        Ok(())
    }

    #[test]
    fn profile_move_retains_recoverable_source_after_effect_ran_and_write_fails() -> Result<()> {
        // D2 residual window: `before_commit` moves the worktree directory before
        // any row is written, so a write failure after it aborts with the effect
        // applied. The transaction does not auto-reverse the effect; instead it
        // keeps both the source row and the durable target copy, leaving a
        // reconcilable state (never a lost row) that recovery can repair.
        let temp = tempdir()?;
        let source_dir = temp.path().join("source-effect-window");
        let target_dir = temp.path().join("target-effect-window");
        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&target_dir)?;
        let source = Storage::new_for_test_path("window-source", source_dir.join("sessions.json"));
        let target = Storage::new_for_test_path("window-target", target_dir.join("sessions.json"));
        let mut before = Instance::new("session", "/repo/session");
        before.source_profile = "window-source".to_string();
        before.group_path = "work".to_string();
        source.update(|instances, groups| {
            instances.push(before.clone());
            groups.push(Group::new("work", "work"));
            Ok(())
        })?;
        target.update(|_instances, _groups| Ok(()))?;
        let after = before.clone();
        let plan = GroupMovePlan::single("work", "work");
        let effect_ran = std::cell::Cell::new(false);

        let result = source.move_instances_to_inner(
            &target,
            &[(before.clone(), after)],
            MoveTransactionPlan {
                profile: ProfileMovePlan {
                    group_move: &plan,
                    merge_complete_post: true,
                    account_swap: false,
                },
                transition: None,
            },
            |_existing, _candidates| Ok(()),
            |_moved| {
                // Stand in for the worktree move / tmux rename effect.
                effect_ran.set(true);
                Ok(())
            },
            |_path| {
                Err(anyhow!(
                    "forced target directory sync failure after the effect"
                ))
            },
        );

        assert!(result.is_err());
        assert!(
            effect_ran.get(),
            "the external effect runs before the failing write"
        );
        let source_rows = source.load()?;
        assert_eq!(
            source_rows.len(),
            1,
            "the source row is retained so the moved directory is reconcilable, not lost"
        );
        assert_eq!(
            target.load()?.len(),
            1,
            "the durable target copy is retained"
        );
        Ok(())
    }

    #[test]
    fn apply_group_move_is_byte_stable_without_semantic_change() -> Result<()> {
        // When a group the move touches is still used by a remaining source
        // instance, `apply_group_move` must leave the source groups byte-for-byte
        // unchanged: the re-tree replays insertion order and preserves metadata,
        // so `source_groups_changed` stays a true semantic signal and an unchanged
        // source is never rewritten or fsynced (point 4 of the review).
        let mut mover = Instance::new("mover", "/repo/mover");
        mover.group_path = "work".to_string();
        let mut stayer = Instance::new("stayer", "/repo/stayer");
        stayer.group_path = "work".to_string();

        // Post-retain source still holds `stayer` in "work"; the mover has left.
        let source_instances = vec![stayer];
        let mut work_group = Group::new("work", "work");
        work_group.collapsed = true;
        work_group.archived_at = Some(crate::time::Timestamp::now());
        let mut source_groups = vec![work_group];
        let target_instances = vec![mover];
        let mut target_groups = Vec::new();

        let before = serde_json::to_vec_pretty(&source_groups)?;
        apply_group_move(
            &GroupMovePlan::single("work", "work"),
            &source_instances,
            &mut source_groups,
            &target_instances,
            &mut target_groups,
        );
        let after = serde_json::to_vec_pretty(&source_groups)?;
        assert_eq!(
            before, after,
            "source groups must be byte-stable, including collapsed/archived metadata"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn profile_move_rejects_shared_storage_lock_inode() -> Result<()> {
        let temp = tempdir()?;
        let source_dir = temp.path().join("source");
        let target_dir = temp.path().join("target");
        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&target_dir)?;
        let source = Storage::new_for_test_path("inode-source", source_dir.join("sessions.json"));
        let target = Storage::new_for_test_path("inode-target", target_dir.join("sessions.json"));
        let mut before = Instance::new("session", "/repo/session");
        before.source_profile = "inode-source".to_string();
        before.group_path = "work".to_string();
        source.update(|instances, groups| {
            instances.push(before.clone());
            groups.push(Group::new("work", "work"));
            Ok(())
        })?;
        target.update(|_instances, groups| {
            groups.push(Group::new("target", "target"));
            Ok(())
        })?;
        let source_lock = source_dir.join(STORAGE_LOCK_FILENAME);
        let target_lock = target_dir.join(STORAGE_LOCK_FILENAME);
        fs::remove_file(&target_lock)?;
        fs::hard_link(&source_lock, &target_lock)?;

        source
            .move_instances_to_inner(
                &target,
                &[((before).clone(), (before).clone())],
                MoveTransactionPlan {
                    profile: ProfileMovePlan {
                        group_move: &GroupMovePlan::single(&before.group_path, &before.group_path),
                        merge_complete_post: true,
                        account_swap: false,
                    },
                    transition: None,
                },
                |_, _| Ok(()),
                |_| Ok(()),
                sync_resolved_parent_directory,
            )
            .expect_err("shared lock inode must be rejected before either flock can self-deadlock");

        assert_eq!(source.load()?.len(), 1);
        assert!(target.load()?.is_empty());

        fs::remove_file(&target_lock)?;
        fs::File::create(&target_lock)?;
        let source_groups = source_dir.join("groups.json");
        let target_groups = target_dir.join("groups.json");
        fs::remove_file(&target_groups)?;
        fs::hard_link(&source_groups, &target_groups)?;
        let effect_ran = std::cell::Cell::new(false);
        source
            .move_instances_to_inner(
                &target,
                &[((before).clone(), (before).clone())],
                MoveTransactionPlan {
                    profile: ProfileMovePlan {
                        group_move: &GroupMovePlan::single(&before.group_path, &before.group_path),
                        merge_complete_post: true,
                        account_swap: false,
                    },
                    transition: None,
                },
                |_, _| Ok(()),
                |_| {
                    effect_ran.set(true);
                    Ok(())
                },
                sync_resolved_parent_directory,
            )
            .expect_err("shared groups inode must be rejected before external effects");
        assert!(!effect_ran.get());
        Ok(())
    }

    #[test]
    fn recent_entry_normalizes_and_uses_basename() {
        let mut inst = Instance::new("s", "/home/me/projects/frontend/");
        inst.tool = "claude".to_string();
        let e = recent_project_entry_for(&inst).expect("single-repo session recorded");
        assert_eq!(e.path, "/home/me/projects/frontend");
        assert_eq!(e.display_name, "frontend");
        assert_eq!(e.tool, "claude");
    }

    #[test]
    fn recent_entry_skips_scratch() {
        // Workspaces hit the same `is_workspace()` early-return branch.
        let mut inst = Instance::new("s", "/tmp/scratch/x");
        inst.scratch = true;
        assert!(recent_project_entry_for(&inst).is_none());
    }

    #[test]
    fn recent_entry_prefers_last_accessed_over_created() {
        let mut inst = Instance::new("s", "/repo");
        let accessed = inst.created_at + crate::time::Duration::hours(5);
        inst.last_accessed_at = Some(accessed);
        let e = recent_project_entry_for(&inst).unwrap();
        assert_eq!(e.last_used_at, accessed.to_rfc3339());
    }

    #[test]
    #[serial]
    fn record_recent_project_upserts_sorts_and_caps() -> Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());

        // Capacity + 5 distinct projects, oldest first.
        for i in 0..(RECENT_PROJECTS_CAP + 5) {
            record_recent_project(RecentProjectEntry {
                path: format!("/p/{i}"),
                display_name: format!("{i}"),
                tool: "claude".to_string(),
                last_used_at: format!("2026-06-15T00:{:02}:00+00:00", i),
            })?;
        }
        let loaded = load_recent_projects()?;
        assert_eq!(loaded.len(), RECENT_PROJECTS_CAP, "capped");
        // Newest first; the 5 oldest were evicted.
        assert_eq!(loaded[0].path, format!("/p/{}", RECENT_PROJECTS_CAP + 4));
        assert!(loaded.iter().all(|p| p.path != "/p/0"));

        // Re-recording an existing path dedupes and refreshes recency.
        record_recent_project(RecentProjectEntry {
            path: format!("/p/{}", RECENT_PROJECTS_CAP + 1),
            display_name: "x".to_string(),
            tool: "claude".to_string(),
            last_used_at: "2026-06-15T23:59:00+00:00".to_string(),
        })?;
        let loaded = load_recent_projects()?;
        assert_eq!(
            loaded.len(),
            RECENT_PROJECTS_CAP,
            "still capped after upsert"
        );
        assert_eq!(loaded[0].path, format!("/p/{}", RECENT_PROJECTS_CAP + 1));
        assert_eq!(
            loaded
                .iter()
                .filter(|p| p.path == format!("/p/{}", RECENT_PROJECTS_CAP + 1))
                .count(),
            1,
            "no duplicate entry"
        );
        Ok(())
    }

    /// Shared harness for the #3459 recovery tests: stores, journals, and
    /// app-global identity/title locks all live below one isolated temp root.
    fn setup_recovery_env(
        tag: &str,
    ) -> Result<(
        tempfile::TempDir,
        AppDirGuard,
        Storage,
        Storage,
        Instance,
        Instance,
    )> {
        let temp = tempfile::TempDir::new()?;
        let guard = isolate_app_dir_at(temp.path());
        let source_dir = temp.path().join(format!("{tag}-source"));
        let target_dir = temp.path().join(format!("{tag}-target"));
        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&target_dir)?;
        let source =
            Storage::new_for_test_path(&format!("{tag}-source"), source_dir.join("sessions.json"));
        let target =
            Storage::new_for_test_path(&format!("{tag}-target"), target_dir.join("sessions.json"));
        let mut before = Instance::new("session", "/repo/session");
        before.source_profile = format!("{tag}-source");
        before.group_path = "work".to_string();
        source.update(|instances, groups| {
            instances.push(before.clone());
            groups.push(Group::new("work", "work"));
            Ok(())
        })?;
        target.update(|_instances, _groups| Ok(()))?;
        let mut after = before.clone();
        after.group_path = "moved".to_string();
        Ok((temp, guard, source, target, before, after))
    }

    fn run_crashing_move(source: &Storage, target: &Storage, point: &'static str) {
        let _crash = ArmedCrashPoint::arm(point);
        // Panic output for the simulated crash is expected noise.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut after = source.load().unwrap().remove(0);
            after.group_path = "moved".to_string();
            let before = source.load().unwrap().remove(0);
            let _ = source.move_instances_to_inner(
                target,
                &[(before, after)],
                MoveTransactionPlan {
                    profile: ProfileMovePlan {
                        group_move: &GroupMovePlan::single("work", "moved"),
                        merge_complete_post: true,
                        account_swap: false,
                    },
                    transition: None,
                },
                |_existing, _candidates| Ok(()),
                |_| Ok(()),
                sync_resolved_parent_directory,
            );
        }));
    }

    #[test]
    #[serial]
    fn profile_move_crash_recovery_target_wins_from_each_crash_point() -> Result<()> {
        // One case per crash point #3459 requires: target write/fsync,
        // source group write/fsync, source session write/fsync. In all
        // three the target copy is already durable when the process dies,
        // so the journal arbitrates: target wins, source copy removed,
        // sidecars consistent, journal consumed, backups left behind.
        for point in [
            "profile-move-target",
            "profile-move-source-groups",
            "profile-move-source-sessions",
        ] {
            let (_temp, _guard, source, target, _before, _after) =
                setup_recovery_env(point.replace('-', "_").as_str())?;
            run_crashing_move(&source, &target, point);

            let (source_rows, target_rows) = (source.load()?, target.load()?);
            assert_eq!(source_rows.len(), 1, "{point}: source row remains");
            assert_eq!(target_rows.len(), 1, "{point}: target copy durable");
            assert_eq!(
                source_rows[0].id, target_rows[0].id,
                "{point}: duplicate id"
            );
            assert_eq!(
                journal_entry_count(&source),
                1,
                "{point}: exactly one journal entry guards the residual"
            );

            let view: Vec<(&str, &Storage)> =
                vec![(source.profile(), &source), (target.profile(), &target)];
            let outcome = reconcile_loaded(&[&source, &target], &view);

            assert!(outcome.repaired, "{point}: repair must run");
            assert!(
                outcome.reports.is_empty(),
                "{point}: no legacy ambiguity may remain: {reports:?}",
                reports = outcome
                    .reports
                    .iter()
                    .map(|r| r.actionable_message())
                    .collect::<Vec<_>>()
            );
            assert!(source.load()?.is_empty(), "{point}: losing source emptied");
            let target_rows = target.load()?;
            assert_eq!(target_rows.len(), 1, "{point}");
            assert_eq!(target_rows[0].group_path, "moved", "{point}");
            let target_groups = target.load_with_groups()?.1;
            assert!(
                target_groups.iter().any(|group| group.path == "moved"),
                "{point}: winning sidecar keeps the moved group"
            );
            let source_groups = source.load_with_groups()?.1;
            assert!(
                !source_groups.iter().any(|group| group.path == "work"),
                "{point}: losing attributable group entry pruned"
            );
            assert_eq!(journal_entry_count(&source), 0, "{point}: journal consumed");
            let backup_count = count_recovery_backups(source.sessions_path());
            assert!(
                backup_count >= 1,
                "{point}: sessions.json backed up before repair"
            );

            // Idempotence: reconciling an already-repaired state is a no-op.
            let outcome = reconcile_loaded(&[&source, &target], &view);
            assert!(!outcome.repaired && outcome.reports.is_empty(), "{point}");
        }
        Ok(())
    }

    #[test]
    #[serial]
    fn profile_move_crash_before_publication_source_wins() -> Result<()> {
        // Crash right after the journal is written but before any row was
        // touched: the evidence says the target never published, so the
        // source row wins and nothing is removed. The leaked journal entry
        // is still consumed as consistent.
        let (temp, _guard, source, target, _before, _after) = setup_recovery_env("prepub")?;
        assert!(
            crate::session::get_app_dir()?.starts_with(temp.path()),
            "identity/title locks must stay below the fixture temp root"
        );
        source.update(|_instances, groups| {
            let mut bystander = Group::new("moved", "moved");
            bystander.collapsed = true;
            groups.push(bystander);
            Ok(())
        })?;
        target.update(|_instances, groups| {
            let mut existing = Group::new("moved", "moved");
            existing.collapsed = true;
            groups.push(existing);
            Ok(())
        })?;
        let source_groups_before = source.load_with_groups()?.1;
        let target_groups_before = target.load_with_groups()?.1;
        run_crashing_move(&source, &target, "profile-move-journal");

        assert_eq!(source.load()?.len(), 1, "source row untouched");
        assert!(target.load()?.is_empty(), "target never published");
        assert_eq!(journal_entry_count(&source), 1);

        let view: Vec<(&str, &Storage)> =
            vec![(source.profile(), &source), (target.profile(), &target)];
        let outcome = reconcile_loaded(&[&source, &target], &view);

        assert!(outcome.repaired, "the leaked journal must be consumed");
        assert!(outcome.reports.is_empty());
        assert_eq!(source.load()?.len(), 1, "source wins, nothing removed");
        assert!(target.load()?.is_empty());
        assert_eq!(source.load_with_groups()?.1, source_groups_before);
        assert_eq!(target.load_with_groups()?.1, target_groups_before);
        assert_eq!(journal_entry_count(&source), 0);
        Ok(())
    }

    /// Journal evidence that cannot prove a winner (#3527) never arbitrates: every copy stays on
    /// disk and the duplicate stays surfaced. Rows collect failures so each guard reports alone.
    #[test]
    fn unprovable_journal_evidence_keeps_duplicates_surfaced() -> Result<()> {
        type Arrange = fn(&Storage, &Storage, &Instance) -> Result<()>;
        fn record(
            entry: &super::super::move_journal::MoveJournalEntry,
            at: &Storage,
        ) -> Result<()> {
            super::super::move_journal::record(entry, at.sessions_path()).map(drop)
        }
        /// Append a duplicate row of `instance` to `storage`, rewinding its
        /// `source_profile` to the store it now lives in, exactly as a
        /// half-finished cross-profile move leaves it.
        fn push_copy(storage: &Storage, instance: &Instance) -> Result<()> {
            storage.update(|instances, _| {
                let mut copy = instance.clone();
                copy.source_profile = storage.profile().to_string();
                instances.push(copy);
                Ok(())
            })
        }
        fn now_ms() -> u64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        }
        fn first_journal_path(storage: &Storage) -> PathBuf {
            super::super::move_journal::scan([storage.sessions_path().to_path_buf()])
                .entries
                .into_iter()
                .next()
                .map(|(path, _)| path)
                .expect("journal entry on disk")
        }
        fn copy_and_record(
            edit: fn(&mut super::super::move_journal::MoveJournalEntry),
        ) -> impl Fn(&Storage, &Storage, &Instance) -> Result<()> {
            move |a, b, before| {
                push_copy(b, before)?;
                let mut entry = fresh_journal_entry(a, b, &before.id);
                edit(&mut entry);
                record(&entry, a)
            }
        }
        let legacy: Arrange = |_, b, before| push_copy(b, before);
        let wrong_version: Arrange = |a, b, before| {
            copy_and_record(|e| e.version = super::super::move_journal::MOVE_JOURNAL_VERSION + 1)(
                a, b, before,
            )
        };
        // Stores untouched since before the entry, so only its age disqualifies it.
        let expired: Arrange = |a, b, before| {
            copy_and_record(|e| e.created_at_epoch_ms = now_ms() - 8 * 24 * 3600 * 1000)(
                a, b, before,
            )?;
            let stale =
                std::time::UNIX_EPOCH + Duration::from_millis(now_ms() - 9 * 24 * 3600 * 1000);
            for storage in [a, b] {
                fs::File::options()
                    .write(true)
                    .open(storage.sessions_path())?
                    .set_modified(stale)?;
            }
            Ok(())
        };
        let edited_after: Arrange = |a, b, before| {
            copy_and_record(|e| e.created_at_epoch_ms = now_ms() - 10 * 60 * 1000)(a, b, before)
        };
        let invalid_id: Arrange =
            |a, b, before| copy_and_record(|e| e.ids = vec!["../escape".into()])(a, b, before);
        let duplicate_ids: Arrange = |a, b, before| {
            let mut entry = fresh_journal_entry(a, b, &before.id);
            entry.ids.push(before.id.clone());
            record(&entry, a)
        };
        let aliased: Arrange = |a, b, before| {
            let mut entry = fresh_journal_entry(a, b, &before.id);
            entry.target_profile = a.profile().to_string();
            entry.target_sessions_path = a.sessions_path().to_path_buf();
            record(&entry, a)
        };
        let target_duplicate: Arrange = |a, b, before| {
            push_copy(b, before)?;
            push_copy(b, before)?;
            record(&fresh_journal_entry(a, b, &before.id), a)
        };
        let same_profile: Arrange = |a, _, before| push_copy(a, before);
        let newer_unresolved: Arrange = |a, b, before| {
            push_copy(b, before)?;
            let mut older = fresh_journal_entry(a, b, &before.id);
            older.created_at_epoch_ms = now_ms() - 60_000;
            record(&older, a)?;
            let mut newer = fresh_journal_entry(b, a, &before.id);
            newer.target_profile = "missing-profile".to_string();
            newer.target_sessions_path = a.sessions_path().with_file_name("missing.json");
            record(&newer, b)
        };
        let newer_opaque: Arrange = |a, b, before| {
            push_copy(b, before)?;
            let mut older = fresh_journal_entry(a, b, &before.id);
            older.created_at_epoch_ms = now_ms() - 60_000;
            record(&older, a)?;
            let journal_dir = b.sessions_path().parent().unwrap().join(".move-journal");
            fs::create_dir_all(&journal_dir)?;
            fs::write(
                journal_dir.join("move-99999999999999999999-1.json"),
                b"not-json",
            )?;
            Ok(())
        };
        // A newer unresolvable X journal shadows the X+Y batch, which must in turn shadow the
        // older Y-only journal.
        let shadowed_batch: Arrange = |a, b, x| {
            let mut y = Instance::new("y", "/repo/y");
            y.source_profile = a.profile().to_string();
            a.update(|instances, _| {
                instances.push(y.clone());
                Ok(())
            })?;
            push_copy(b, x)?;
            push_copy(b, &y)?;
            let now = now_ms();
            let mut j1 = fresh_journal_entry(a, b, &y.id);
            j1.created_at_epoch_ms = now - 120_000;
            let mut j2 = fresh_journal_entry(b, a, &x.id);
            j2.ids.push(y.id.clone());
            j2.ids.sort();
            j2.created_at_epoch_ms = now - 60_000;
            let mut j3 = fresh_journal_entry(a, b, &x.id);
            j3.target_profile = "missing".to_string();
            j3.target_sessions_path = a.sessions_path().with_file_name("missing.json");
            j3.created_at_epoch_ms = now;
            record(&j1, a)?;
            record(&j2, b)?;
            record(&j3, a)
        };
        // (tag, arrange, reconcile source only, reports, rows (a, b), journals left in a,
        // entry permanently blacklisted)
        let cases: [(&str, Arrange, bool, usize, (usize, usize), usize, bool); 12] = [
            ("legacy", legacy, false, 1, (1, 1), 0, false),
            ("wrong-version", wrong_version, false, 1, (1, 1), 1, false),
            ("expired", expired, false, 1, (1, 1), 1, false),
            ("edited-after", edited_after, false, 1, (1, 1), 1, true),
            ("invalid-id", invalid_id, false, 1, (1, 1), 1, true),
            ("duplicate-ids", duplicate_ids, false, 0, (1, 0), 1, true),
            ("aliased", aliased, true, 0, (1, 0), 1, true),
            (
                "target-duplicate",
                target_duplicate,
                false,
                1,
                (1, 2),
                1,
                false,
            ),
            ("same-profile", same_profile, true, 1, (2, 0), 0, false),
            (
                "newer-unresolved",
                newer_unresolved,
                false,
                1,
                (1, 1),
                1,
                false,
            ),
            ("newer-opaque", newer_opaque, false, 1, (1, 1), 1, false),
            ("shadowed-batch", shadowed_batch, false, 2, (2, 2), 2, false),
        ];
        let mut failures = Vec::new();
        for (tag, arrange, source_only, reports, rows, journals, blacklisted) in cases {
            let check = || -> Result<()> {
                let (_temp, _guard, a, b, before, _after) = setup_recovery_env(tag)?;
                arrange(&a, &b, &before)?;
                let view: Vec<(&str, &Storage)> = if source_only {
                    vec![(a.profile(), &a)]
                } else {
                    vec![(a.profile(), &a), (b.profile(), &b)]
                };
                let outcome = if source_only {
                    reconcile_loaded(&[&a], &view)
                } else {
                    reconcile_loaded(&[&a, &b], &view)
                };
                anyhow::ensure!(!outcome.repaired, "arbitrated");
                anyhow::ensure!(outcome.reports.len() == reports, "{:?}", outcome.reports);
                anyhow::ensure!((a.load()?.len(), b.load()?.len()) == rows, "rows changed");
                anyhow::ensure!(journal_entry_count(&a) == journals, "journal consumed");
                if blacklisted {
                    anyhow::ensure!(
                        unusable_journal_entries_contains(&first_journal_path(&a)),
                        "entry not blacklisted"
                    );
                }
                if let Some(report) = outcome.reports.first().filter(|_| tag == "legacy") {
                    let message = report.actionable_message();
                    anyhow::ensure!(report.id == before.id && report.copies.len() == 2);
                    anyhow::ensure!(
                        message.contains(&before.id)
                            && message.contains("sessions.json")
                            && message.contains(a.profile())
                            && message.contains(b.profile()),
                        "{message}"
                    );
                }
                Ok(())
            };
            if let Err(error) = check() {
                failures.push(format!("{tag}: {error:#}"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        Ok(())
    }

    #[test]
    fn resolve_miss_is_transient_not_permanent() -> Result<()> {
        // A journal whose target store is missing from the loaded view is a
        // transient skip, not corruption: the same entry must repair once the
        // missing profile appears, which is exactly the single-profile ->
        // unified switch flow.
        let (_temp, _guard, source, target, before, _after) = setup_recovery_env("resolvemiss")?;
        target.update(|instances, _| {
            let mut copy = before.clone();
            copy.source_profile = target.profile().to_string();
            instances.push(copy);
            Ok(())
        })?;
        super::super::move_journal::record(
            &fresh_journal_entry(&source, &target, &before.id),
            source.sessions_path(),
        )?;

        // First pass: only the source profile is loaded (single-profile mode).
        let source_only_view: Vec<(&str, &Storage)> = vec![(source.profile(), &source)];
        let outcome = reconcile_loaded(&[&source], &source_only_view);
        assert!(!outcome.repaired, "nothing to arbitrate without the target");
        assert_eq!(
            journal_entry_count(&source),
            1,
            "entry must survive the miss"
        );

        // Second pass: unified view. The previously skipped entry repairs.
        let full_view: Vec<(&str, &Storage)> =
            vec![(source.profile(), &source), (target.profile(), &target)];
        let outcome = reconcile_loaded(&[&source, &target], &full_view);
        assert!(
            outcome.repaired,
            "resolve-miss must not poison later passes"
        );
        assert!(source.load()?.is_empty());
        assert_eq!(journal_entry_count(&source), 0);
        Ok(())
    }

    #[test]
    fn multi_id_batch_arbitrates_surviving_ids_and_skips_vanished_ones() -> Result<()> {
        // Mixed batch: id `a` is duplicated (target published -> target wins,
        // source copy removed); id `b` vanished from both stores (hand
        // resolved). The batch arbitrates `a`, consumes the journal, and
        // touches nothing for `b`.
        let (_temp, _guard, source, target, before, _after) = setup_recovery_env("multi")?;
        // Never persisted anywhere: hand-resolved before recovery ran.
        let vanished_id = Instance::new("vanished", "/repo/vanished").id;
        target.update(|instances, _| {
            let mut copy = before.clone();
            copy.source_profile = target.profile().to_string();
            instances.push(copy);
            Ok(())
        })?;
        let mut entry = fresh_journal_entry(&source, &target, &before.id);
        entry.ids.push(vanished_id.clone());
        entry.ids.sort();
        super::super::move_journal::record(&entry, source.sessions_path())?;

        let view: Vec<(&str, &Storage)> =
            vec![(source.profile(), &source), (target.profile(), &target)];
        let outcome = reconcile_loaded(&[&source, &target], &view);

        assert!(outcome.repaired, "the duplicated sibling must arbitrate");
        assert!(outcome.reports.is_empty());
        assert!(
            !source.load()?.iter().any(|row| row.id == before.id),
            "loser copy removed"
        );
        assert_eq!(target.load()?.len(), 1, "winner kept");
        assert!(
            !journal_entry_scan_ids(&source)
                .iter()
                .any(|id| id == &before.id),
            "journal consumed despite the vanished sibling"
        );
        Ok(())
    }

    #[test]
    fn dual_storage_lock_blocks_target_only_writer() -> Result<()> {
        let (_temp, _guard, source, target, _before, _after) = setup_recovery_env("dual-lock")?;
        let target_path = target.sessions_path().to_path_buf();
        let (contended_tx, contended_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mut writer = None;

        let (contended, entered_early) = with_two_storage_locks(&source, &target, || {
            writer = Some(std::thread::spawn(move || {
                let target = Storage::new_for_test_path("dual-lock-target", target_path);
                let _observer = observe_lock_contention_for_test(contended_tx);
                target
                    .update(|instances, _| {
                        instances.clear();
                        Ok(())
                    })
                    .unwrap();
                done_tx.send(()).unwrap();
            }));
            let contended = contended_rx.recv_timeout(Duration::from_secs(2));
            let entered_early = done_rx.try_recv().is_ok();
            // Return the observations so assertion failure cannot retain the locks.
            Ok((contended, entered_early))
        })?;

        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("target writer proceeds after dual lock release");
        writer.unwrap().join().unwrap();
        assert!(
            contended.is_ok(),
            "target writer never demonstrated lock contention"
        );
        assert!(
            !entered_early,
            "target writer entered before dual lock release"
        );
        Ok(())
    }

    #[test]

    fn post_repair_load_error_prevents_home_reload_and_keeps_report() -> Result<()> {
        let (temp, _guard, source, target, before, _after) = setup_recovery_env("reload-fallback")?;
        target.update(|instances, _| {
            let mut copy = before.clone();
            copy.source_profile = target.profile().to_string();
            instances.push(copy);
            Ok(())
        })?;
        let entry = fresh_journal_entry(&source, &target, &before.id);
        super::super::move_journal::record(&entry, source.sessions_path())?;
        let bad_dir = temp.path().join("bad");
        fs::create_dir_all(&bad_dir)?;
        let bad = Storage::new_for_test_path("bad", bad_dir.join("sessions.json"));
        fs::write(bad.sessions_path(), b"not-json")?;
        let stores: Vec<(&str, &Storage)> = vec![
            (source.profile(), &source),
            (target.profile(), &target),
            (bad.profile(), &bad),
        ];

        let outcome = reconcile_loaded(&[&source, &target, &bad], &stores);

        assert!(source.load()?.is_empty(), "repair reached disk");
        assert_eq!(target.load()?.len(), 1);
        assert!(
            !outcome.repaired,
            "Home must keep pre-repair loads instead of repeating the failed reload"
        );
        assert_eq!(outcome.reports.len(), 1, "ambiguity remains surfaced");
        Ok(())
    }

    #[test]
    fn target_still_holds_checks_every_loser_id() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("sessions.json");
        let winner = Instance::new("winner", "/repo/winner");
        let bystander = Instance::new("bystander", "/repo/bystander");
        let rows = vec![winner.clone(), bystander.clone()];
        fs::write(&path, serde_json::to_vec_pretty(&rows)?)?;

        // Both present -> holds. One missing -> does not hold. No file -> no.
        assert!(target_still_holds(&path, std::slice::from_ref(&winner.id))?);
        assert!(!target_still_holds(
            &path,
            &[winner.id.clone(), "gone".to_string()]
        )?);

        // A corrupt row is skipped the way Storage::load quarantines it: the
        // surviving winner still holds instead of wedging the repair into
        // retrying forever.
        let mut corrupt_row = serde_json::Map::new();
        corrupt_row.insert("id".to_string(), serde_json::Value::from(42));
        let mixed = vec![
            serde_json::Value::Object(corrupt_row),
            serde_json::to_value(&winner)?,
        ];
        fs::write(&path, serde_json::to_vec_pretty(&mixed)?)?;
        assert!(target_still_holds(&path, std::slice::from_ref(&winner.id))?);

        fs::remove_file(&path)?;
        assert!(!target_still_holds(&path, &[winner.id])?);
        Ok(())
    }

    fn journal_entry_count(source: &Storage) -> usize {
        super::super::move_journal::scan([source.sessions_path().to_path_buf()])
            .entries
            .len()
    }

    fn journal_entry_scan_ids(source: &Storage) -> Vec<String> {
        super::super::move_journal::scan([source.sessions_path().to_path_buf()])
            .entries
            .into_iter()
            .filter_map(|(_, parsed)| parsed.ok())
            .flat_map(|entry| entry.ids)
            .collect()
    }

    #[test]
    fn group_repair_scope_matches_apply_group_move() -> Result<()> {
        // Table over subtree mode: an explicit memberless child under the
        // moved path survives a single-group repair (apply_group_move's
        // non-subtree branch preserves explicit descendants) and is pruned
        // for a subtree move. Either way the losing path itself is pruned.
        // Single move: apply_group_move's non-subtree branch keeps the
        // moved-path row alive while an explicit child survives. Subtree
        // move: the whole moved namespace goes.
        let cases = [
            ("gscope-single", false, true, true),
            ("gscope-subtree", true, false, false),
        ];
        for (tag, move_subtree, path_survives, child_survives) in cases {
            let (_temp, _guard, source, target, before, _after) = setup_recovery_env(tag)?;
            source.update(|_instances, groups| {
                let mut child = Group::new("archive", "work/archive");
                child.collapsed = true;
                groups.push(child);
                Ok(())
            })?;
            target.update(|instances, _| {
                let mut copy = before.clone();
                copy.source_profile = target.profile().to_string();
                instances.push(copy);
                Ok(())
            })?;
            let entry = super::super::move_journal::MoveJournalEntry {
                group_move_subtree: move_subtree,
                ..fresh_journal_entry(&source, &target, &before.id)
            };
            super::super::move_journal::record(&entry, source.sessions_path())?;

            let view: Vec<(&str, &Storage)> =
                vec![(source.profile(), &source), (target.profile(), &target)];
            let outcome = reconcile_loaded(&[&source, &target], &view);

            assert!(outcome.repaired, "{tag}");
            assert!(outcome.reports.is_empty(), "{tag}");
            assert!(source.load()?.is_empty(), "{tag}: loser emptied");
            let source_groups = source.load_with_groups()?.1;
            assert_eq!(
                source_groups.iter().any(|group| group.path == "work"),
                path_survives,
                "{tag}: moved-path row must mirror apply_group_move"
            );
            assert_eq!(
                source_groups
                    .iter()
                    .any(|group| group.path == "work/archive"),
                child_survives,
                "{tag}: explicit descendant handling must mirror apply_group_move"
            );
            assert_eq!(journal_entry_count(&source), 0, "{tag}");
        }
        Ok(())
    }

    #[test]
    fn chained_move_journals_apply_newest_intent_first() -> Result<()> {
        // J1 records A -> B and leaks after completion. J2 is the newer
        // reverse B -> A move and crashes after publishing A, leaving both
        // stores populated. The newest intent must win.
        let (_temp, _guard, a, b, before, _after) = setup_recovery_env("chain")?;
        b.update(|instances, _| {
            let mut copy = before.clone();
            copy.source_profile = b.profile().to_string();
            instances.push(copy);
            Ok(())
        })?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis() as u64;
        let mut j1 = fresh_journal_entry(&a, &b, &before.id);
        j1.created_at_epoch_ms = now;
        let mut j2 = fresh_journal_entry(&b, &a, &before.id);
        j2.group_move_source_path = "moved".to_string();
        j2.group_move_target_path = "work".to_string();
        j2.created_at_epoch_ms = now;
        super::super::move_journal::record(&j1, a.sessions_path())?;
        super::super::move_journal::record(&j2, b.sessions_path())?;

        let view: Vec<(&str, &Storage)> = vec![(a.profile(), &a), (b.profile(), &b)];
        let outcome = reconcile_loaded(&[&a, &b], &view);

        assert!(outcome.repaired);
        assert!(outcome.reports.is_empty());
        assert_eq!(a.load()?.len(), 1, "new reverse-move target survives");
        assert!(b.load()?.is_empty(), "superseded profile is emptied");
        assert_eq!(journal_entry_count(&a), 0);
        assert_eq!(journal_entry_count(&b), 0);
        Ok(())
    }

    #[test]
    fn group_repair_preserves_indirect_metadata_and_other_side_name() -> Result<()> {
        let (_temp, _guard, source, target, before, _after) = setup_recovery_env("gparity")?;
        let archived_at = crate::time::Timestamp::now();
        source.update(|_instances, groups| {
            let work = groups
                .iter_mut()
                .find(|group| group.path == "work")
                .unwrap();
            work.collapsed = true;
            work.archived_at = Some(archived_at);
            let mut indirect = Group::new("b", "work/a/b");
            indirect.collapsed = true;
            groups.push(indirect);
            let mut bystander = Group::new("moved", "moved");
            bystander.collapsed = true;
            groups.push(bystander);
            Ok(())
        })?;
        target.update(|instances, _| {
            let mut copy = before.clone();
            copy.source_profile = target.profile().to_string();
            instances.push(copy);
            Ok(())
        })?;
        let entry = fresh_journal_entry(&source, &target, &before.id);
        super::super::move_journal::record(&entry, source.sessions_path())?;

        let view: Vec<(&str, &Storage)> =
            vec![(source.profile(), &source), (target.profile(), &target)];
        let outcome = reconcile_loaded(&[&source, &target], &view);

        assert!(outcome.repaired);
        let groups = source.load_with_groups()?.1;
        let work = groups.iter().find(|group| group.path == "work").unwrap();
        assert!(
            work.collapsed,
            "indirect descendant preserves parent metadata"
        );
        assert_eq!(work.archived_at, Some(archived_at));
        assert!(groups.iter().any(|group| group.path == "work/a/b"));
        let bystander = groups.iter().find(|group| group.path == "moved").unwrap();
        assert!(
            bystander.collapsed,
            "other-side name is unrelated on source"
        );
        Ok(())
    }

    #[test]
    fn journal_is_durable_before_external_effect_runs() -> Result<()> {
        let (_temp, _guard, source, target, before, after) = setup_recovery_env("effect-order")?;
        let effect_ran = std::cell::Cell::new(false);
        let crash = ArmedCrashPoint::arm("profile-move-journal");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = source.move_instances_to_inner(
                &target,
                &[(before, after)],
                MoveTransactionPlan {
                    profile: ProfileMovePlan {
                        group_move: &GroupMovePlan::single("work", "moved"),
                        merge_complete_post: true,
                        account_swap: false,
                    },
                    transition: None,
                },
                |_existing, _candidates| Ok(()),
                |_| {
                    effect_ran.set(true);
                    Ok(())
                },
                sync_resolved_parent_directory,
            );
        }));
        drop(crash);
        assert!(result.is_err(), "journal crash point must fire");
        assert!(
            !effect_ran.get(),
            "journal must precede the external effect"
        );
        assert_eq!(journal_entry_count(&source), 1);
        Ok(())
    }

    #[test]
    fn failed_repair_directory_sync_retains_journal() -> Result<()> {
        let (_temp, _guard, source, target, before, _after) = setup_recovery_env("sync-fail")?;
        target.update(|instances, _| {
            let mut copy = before.clone();
            copy.source_profile = target.profile().to_string();
            instances.push(copy);
            Ok(())
        })?;
        let entry = fresh_journal_entry(&source, &target, &before.id);
        let journal_path = super::super::move_journal::record(&entry, source.sessions_path())?;
        let stores: Vec<(&str, &Storage)> =
            vec![(source.profile(), &source), (target.profile(), &target)];
        let error = repair_journal_entry_with_sync(&entry, &stores, &journal_path, |_path| {
            Err(anyhow!("forced repaired-profile sync failure"))
        })
        .expect_err("failed durability barrier must fail recovery completion");
        assert!(error.to_string().contains("not made durable"));
        assert!(source.load()?.is_empty(), "repair row write reached disk");
        assert_eq!(journal_entry_count(&source), 1, "evidence must remain");

        let retry_error = repair_journal_entry_with_sync(&entry, &stores, &journal_path, |_path| {
            Err(anyhow!("forced retry sync failure"))
        })
        .expect_err("no-loser retry must repeat the durability barrier");
        assert!(retry_error.to_string().contains("not made durable"));
        assert_eq!(journal_entry_count(&source), 1, "retry keeps evidence too");

        let outcome = reconcile_loaded(&[&source, &target], &stores);
        assert!(outcome.repaired, "rerun consumes retained evidence safely");
        assert_eq!(journal_entry_count(&source), 0);
        Ok(())
    }

    #[test]
    fn repaired_profile_sync_covers_sessions_and_groups_paths() -> Result<()> {
        let (_temp, _guard, source, _target, _before, _after) = setup_recovery_env("sync-both")?;
        let mut calls = Vec::new();

        sync_repaired_profile_durably(&source, |path| {
            calls.push(path.to_path_buf());
            Ok(())
        })?;

        assert_eq!(
            calls,
            vec![
                source.sessions_path().to_path_buf(),
                source.sessions_path().with_file_name("groups.json"),
            ]
        );
        Ok(())
    }

    #[test]
    fn recovery_backups_keep_the_newest_three_and_sync_their_directory() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("profile/sessions.json");
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"[]")?;
        for stamp in 1..=5 {
            fs::write(
                path.with_file_name(format!("sessions.json.pre-recovery-{stamp}")),
                stamp.to_string(),
            )?;
        }
        let stamps = || -> Result<Vec<u128>> {
            let mut stamps: Vec<u128> = fs::read_dir(path.parent().unwrap())?
                .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
                .filter_map(|name| {
                    name.to_string_lossy()
                        .strip_prefix("sessions.json.pre-recovery-")
                        .and_then(|value| value.parse().ok())
                })
                .collect();
            stamps.sort();
            Ok(stamps)
        };
        let mut synced = Vec::new();
        let backups = repair_backups(&path)?;

        prune_backups_beside(&path, &backups, |candidate| {
            synced.push(candidate.to_path_buf());
            Ok(())
        })?;
        assert_eq!(
            synced,
            vec![path.clone()],
            "prune syncs the backup directory"
        );
        assert_eq!(
            stamps()?,
            [4, 5],
            "the prune leaves room for the caller's own copy"
        );

        backup_before_repair(&path)?;
        let stamps = stamps()?;
        assert_eq!(stamps.len(), BACKUPS_TO_KEEP);
        assert_eq!(&stamps[..2], &[4, 5], "oldest backups are pruned");
        Ok(())
    }

    /// Below the saturated end of the stamp space, a backup is named strictly
    /// above every sibling, so a second one cannot land on the first. The
    /// planted sibling carries a far-future stamp, so this fails against a
    /// `SystemTime::now()` naming rule whatever the clock and the filesystem do.
    /// The saturated case sorts the other way, and its test says so.
    #[test]
    fn a_backup_is_named_above_a_sibling_below_the_saturated_space() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("sessions.json");
        let planted = u128::MAX / 2;
        fs::write(
            path.with_file_name(format!("sessions.json.pre-migration-{planted}")),
            b"planted",
        )?;
        fs::write(&path, b"live")?;

        backup_before_migration(&path)?;

        let backups = migration_backups(&path)?;
        assert_eq!(backups.len(), 2, "the planted sibling must survive");
        assert_eq!(backups[0].0, planted);
        assert!(
            backups[1].0 > planted,
            "new copy must sort last: {backups:?}"
        );
        assert_eq!(fs::read(&backups[1].1)?, b"live");
        fs::write(&path, b"later")?;
        backup_before_migration(&path)?;
        let backups = migration_backups(&path)?;
        assert_eq!(backups.len(), 3, "an earlier copy must never be reused");
        assert_eq!(fs::read(&backups[1].1)?, b"live");
        assert_eq!(fs::read(&backups[2].1)?, b"later");
        Ok(())
    }

    /// An entry the prune cannot remove must not stop it. The fixture puts a
    /// directory at the oldest name and a removable file right after it, so a
    /// prune that broke on the failure would leave the second one behind: the
    /// continuation is what the assertions below distinguish.
    #[test]
    fn a_prune_that_cannot_remove_the_oldest_still_removes_the_next() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("sessions.json");
        let blocked = path.with_file_name("sessions.json.pre-migration-1");
        let removable = path.with_file_name("sessions.json.pre-migration-2");
        fs::create_dir(&blocked)?;
        fs::write(&removable, b"two")?;
        fs::write(
            path.with_file_name("sessions.json.pre-migration-3"),
            b"three",
        )?;
        fs::write(
            path.with_file_name(format!("sessions.json.pre-migration-{}", u128::MAX)),
            b"top",
        )?;
        fs::write(&path, b"live")?;

        backup_before_migration(&path)?;

        assert!(blocked.is_dir(), "the entry it could not remove stays");
        assert!(!removable.exists(), "the prune carried on past the failure");
        assert!(
            migration_backups(&path)?
                .iter()
                .any(|(_, candidate)| fs::read(candidate).is_ok_and(|bytes| bytes == b"live")),
            "the copy this call made must survive"
        );
        Ok(())
    }

    /// Foreign entries past any clock this build can read fill the retention
    /// window. The copy this call makes must survive the prune it triggers, so
    /// the test plants enough of them that the prune has work to do.
    #[test]
    fn a_saturated_stamp_space_keeps_the_copy_its_own_prune_would_take() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("sessions.json");
        for planted in [
            1_000_000_000_000_000_000_000_000_000_000u128,
            2_000_000_000_000_000_000_000_000_000_000u128,
            u128::MAX,
        ] {
            fs::write(
                path.with_file_name(format!("sessions.json.pre-migration-{planted}")),
                format!("planted-{planted}"),
            )?;
        }
        fs::write(&path, b"first")?;

        backup_before_migration(&path)?;

        let backups = migration_backups(&path)?;
        assert_eq!(
            backups.len(),
            BACKUPS_TO_KEEP,
            "the window stays bounded: {backups:?}"
        );
        assert_eq!(
            fs::read(&backups[0].1)?,
            b"first",
            "the copy this call made must outlive its own prune"
        );
        Ok(())
    }

    /// Two copies in a row against one saturated sibling: each call must keep
    /// its own copy and neither may reuse a name already on disk.
    #[test]
    fn a_saturated_stamp_space_never_reuses_a_taken_name() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("sessions.json");
        fs::write(
            path.with_file_name(format!("sessions.json.pre-migration-{}", u128::MAX)),
            b"planted",
        )?;

        fs::write(&path, b"first")?;
        backup_before_migration(&path)?;
        fs::write(&path, b"second")?;
        backup_before_migration(&path)?;

        let backups = migration_backups(&path)?;
        assert_eq!(backups.len(), 3, "both copies must land: {backups:?}");
        let landed: Vec<Vec<u8>> = backups
            .iter()
            .map(|(_, candidate)| fs::read(candidate).unwrap())
            .collect();
        assert!(landed.contains(&b"planted".to_vec()));
        assert!(landed.contains(&b"first".to_vec()));
        assert!(landed.contains(&b"second".to_vec()));
        Ok(())
    }

    /// A downgrade is served from the migration ring, and a repair's own copies
    /// are interchangeable while these are not, so the two must not share a
    /// budget: two repairs used to evict the one copy an older build can read.
    #[test]
    fn repairs_never_evict_the_migration_ring() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("sessions.json");
        for content in [b"pre-v029".as_slice(), b"post-v029"] {
            fs::write(&path, content)?;
            backup_before_migration(&path)?;
        }
        let downgrade_copy = fs::read(&migration_backups(&path)?[0].1)?;

        for _ in 0..4 {
            backup_before_repair(&path)?;
        }

        assert_eq!(
            migration_backups(&path)?.len(),
            2,
            "the migration ring must be untouched by repairs"
        );
        assert_eq!(
            fs::read(&migration_backups(&path)?[0].1)?,
            downgrade_copy,
            "the copy an older build can read must still be the oldest"
        );
        Ok(())
    }

    fn fresh_journal_entry(
        source: &Storage,
        target: &Storage,
        id: &str,
    ) -> super::super::move_journal::MoveJournalEntry {
        super::super::move_journal::MoveJournalEntry {
            version: super::super::move_journal::MOVE_JOURNAL_VERSION,
            ids: vec![id.to_string()],
            source_profile: source.profile().to_string(),
            target_profile: target.profile().to_string(),
            source_sessions_path: source.sessions_path().to_path_buf(),
            target_sessions_path: target.sessions_path().to_path_buf(),
            group_move_source_path: "work".to_string(),
            group_move_target_path: "moved".to_string(),
            group_move_subtree: false,
            created_at_epoch_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
        }
    }

    #[test]
    fn recovery_survives_a_panic_mid_repair_and_stays_idempotent() -> Result<()> {
        // A panic between the repair write and the journal consumption must
        // leave a state a plain rerun converges on, and further reruns are
        // exact no-ops.
        let (_temp, _guard, source, target, _before, _after) = setup_recovery_env("midpanic")?;
        run_crashing_move(&source, &target, "profile-move-source-sessions");
        assert_eq!(journal_entry_count(&source), 1);

        let view: Vec<(&str, &Storage)> =
            vec![(source.profile(), &source), (target.profile(), &target)];
        {
            // Guard scoped to the interrupted pass only, so its Drop runs
            // before the converging rerun below.
            let _crash = ArmedCrashPoint::arm("profile-repair-source-written");
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                reconcile_loaded(&[&source, &target], &view);
            }));
        }
        // The interrupted pass wrote the repaired source but died before
        // consuming the journal; the rerun finishes the job.
        let outcome = reconcile_loaded(&[&source, &target], &view);
        assert!(outcome.repaired || journal_entry_count(&source) == 0);
        assert!(outcome.reports.is_empty());
        assert!(source.load()?.is_empty());
        assert_eq!(target.load()?.len(), 1);
        assert_eq!(journal_entry_count(&source), 0);

        let outcome = reconcile_loaded(&[&source, &target], &view);
        assert!(
            !outcome.repaired && outcome.reports.is_empty(),
            "rerun is a no-op"
        );
        Ok(())
    }

    /// Run one reconciliation pass over freshly loaded copies of the given
    /// storages, matching the production call shape (borrowed views only).
    fn reconcile_loaded(
        storages: &[&Storage],
        view: &[(&str, &Storage)],
    ) -> super::ReconciliationOutcome {
        let loaded = collect_loaded(storages);
        let refs: Vec<(&str, &[Instance])> = loaded
            .iter()
            .map(|(name, instances)| (name.as_str(), instances.as_slice()))
            .collect();
        super::reconcile_profile_duplicates(&refs, view)
    }

    fn collect_loaded(storages: &[&Storage]) -> Vec<(String, Vec<Instance>)> {
        storages
            .iter()
            .map(|storage| {
                (
                    storage.profile().to_string(),
                    storage.load().unwrap_or_default(),
                )
            })
            .collect()
    }

    fn count_recovery_backups(sessions_path: &Path) -> usize {
        let dir = match sessions_path.parent() {
            Some(dir) => dir,
            None => return 0,
        };
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .contains(".pre-recovery-")
                    })
                    .count()
            })
            .unwrap_or(0)
    }
}
