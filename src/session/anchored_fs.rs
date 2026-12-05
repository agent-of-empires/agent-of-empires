//! File operations rooted at a directory descriptor.

use anyhow::{bail, Context, Result};
use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{open, openat, renameat, AtFlags, OFlag};
use nix::sys::stat::{fstat, fstatat, mkdirat, FileStat, Mode};
use nix::unistd::{linkat, unlinkat, UnlinkatFlags};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

const CONFLICT_NAME_ATTEMPTS: u32 = 100;
static FILE_EXCHANGE_DEVICES: LazyLock<parking_lot::Mutex<HashSet<libc::dev_t>>> =
    LazyLock::new(parking_lot::Mutex::default);

#[derive(Debug)]
pub(crate) struct AnchoredDir {
    root: PathBuf,
    fd: OwnedFd,
}

pub(crate) struct FilePublication<'a> {
    pub(crate) staging: &'a AnchoredDir,
    pub(crate) validate: &'a dyn Fn() -> Result<()>,
}

pub(crate) struct FileExchange<'a> {
    pub(crate) validate: &'a dyn Fn() -> Result<()>,
    pub(crate) version: &'a dyn Fn(&mut File) -> Result<Option<String>>,
    pub(crate) expected: &'a str,
}

#[derive(Debug)]
pub(crate) enum FileExchangeResult {
    Saved,
    Conflict { preserved: Option<PathBuf> },
}

#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub(crate) struct FileExchangeUncertain(anyhow::Error);

struct FileStage<'a> {
    directory: &'a OwnedFd,
    name: OsString,
    file: File,
    cleanup: bool,
}

impl<'a> FileStage<'a> {
    fn new(directory: &'a OwnedFd, reader: &mut impl Read) -> Result<Self> {
        let name = OsString::from(format!(".aoe-copy-{}", uuid::Uuid::new_v4()));
        let fd = openat(
            directory,
            name.as_os_str(),
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )
        .context("creating anchored file stage")?;
        let mut stage = Self {
            directory,
            name,
            file: File::from(fd),
            cleanup: true,
        };
        std::io::copy(reader, &mut stage.file).context("copying anchored file stage")?;
        stage.file.sync_all()?;
        Ok(stage)
    }
}

impl Drop for FileStage<'_> {
    fn drop(&mut self) {
        if self.cleanup {
            if let (Ok(held), Ok(entry)) = (
                fstat(&self.file),
                fstatat(
                    self.directory,
                    self.name.as_os_str(),
                    AtFlags::AT_SYMLINK_NOFOLLOW,
                ),
            ) {
                if same_inode(&held, &entry) {
                    let _ = unlinkat(
                        self.directory,
                        self.name.as_os_str(),
                        UnlinkatFlags::NoRemoveDir,
                    );
                }
            }
        }
    }
}

fn same_inode(left: &FileStat, right: &FileStat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileExchangePhase {
    Staged,
    BeforeExchange,
    AfterExchange,
    BeforeUndo,
    UndoExchange,
    Probe,
}

#[cfg(test)]
type FileExchangeHook = Box<dyn Fn(FileExchangePhase, &Path, &Path)>;

#[cfg(test)]
fn file_exchange_hook(phase: FileExchangePhase, target: &Path, staged: &Path) {
    FILE_EXCHANGE_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(phase, target, staged);
        }
    });
}

#[cfg(test)]
thread_local! {
    pub(crate) static FILE_EXCHANGE_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FILE_EXCHANGE_HOOK: std::cell::RefCell<Option<FileExchangeHook>> = const { std::cell::RefCell::new(None) };
    /// Runs between the replace and its post-check in `publish_staged`.
    static AFTER_REPLACE: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static FAIL_SYNC_ONCE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct ResetExchangeHooks;

#[cfg(test)]
impl Drop for ResetExchangeHooks {
    fn drop(&mut self) {
        FILE_EXCHANGE_HOOK.set(None);
        FAIL_SYNC_ONCE.set(None);
        crate::process::EXCHANGE_ERROR.set(None);
    }
}

/// A user-managed file link resolved once, without creating directories.
#[derive(Debug)]
pub(crate) struct ResolvedDataFile {
    parent: AnchoredDir,
    leaf: OsString,
    _source: Option<AnchoredDir>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DataFileStamp {
    device: libc::dev_t,
    inode: libc::ino_t,
    size: libc::off_t,
    mode: libc::mode_t,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl ResolvedDataFile {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let parent = path.parent().context("data file needs a parent")?;
        let parent = AnchoredDir::open(if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        })?;
        let leaf = path
            .file_name()
            .context("data file needs a leaf")?
            .to_owned();
        Self::resolve(parent, leaf)
    }

    fn resolve(mut parent: AnchoredDir, mut leaf: OsString) -> Result<Self> {
        let mut source = None;
        for hop in 0..=32 {
            let target = match nix::fcntl::readlinkat(&parent.fd, leaf.as_os_str()) {
                Ok(target) => PathBuf::from(target),
                Err(Errno::EINVAL) | Err(Errno::ENOENT) => {
                    return Ok(Self {
                        parent,
                        leaf,
                        _source: source,
                    });
                }
                Err(error) => return Err(error).context("resolving data-file link"),
            };
            if hop == 32 {
                bail!("data-file symlink chain too deep");
            }
            let target_parent = target.parent().context("data-file link needs a parent")?;
            let target_parent = if target_parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                target_parent
            };
            let next = AnchoredDir {
                fd: openat(
                    &parent.fd,
                    target_parent,
                    OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_RDONLY,
                    Mode::empty(),
                )
                .context("opening data-file target directory")?,
                root: parent.root.join(target_parent),
            };
            leaf = target
                .file_name()
                .context("data-file link needs a leaf")?
                .to_owned();
            if source.is_none() {
                source = Some(parent);
            }
            parent = next;
        }
        unreachable!()
    }

    pub(crate) fn same_target(&self, other: &Self) -> Result<bool> {
        if self.leaf != other.leaf {
            return Ok(false);
        }
        let left = fstat(&self.parent.fd)?;
        let right = fstat(&other.parent.fd)?;
        Ok(left.st_dev == right.st_dev && left.st_ino == right.st_ino)
    }

    pub(crate) fn open_sidecar(&self) -> Result<(File, PathBuf)> {
        let mut name = OsString::from(".");
        name.push(&self.leaf);
        name.push(".lock");
        self.parent.open_lock(&name)
    }

    pub(crate) fn read_recovery_bytes(&self) -> Result<Option<Vec<u8>>> {
        let fd = match openat(
            &self.parent.fd,
            self.leaf.as_os_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error).context("opening recovery evidence"),
        };
        let mut file = File::from(fd);
        crate::process::validate_recovery_file(&file)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    pub(crate) fn quarantine_recovery_bytes(&self, bytes: &[u8]) -> Result<PathBuf> {
        use std::io::Write;
        let mut name = self.leaf.clone();
        name.push(format!(".quarantine-{}", uuid::Uuid::new_v4()));
        let mut copy = self
            .parent
            .create_new_regular(Path::new(&name))?
            .context("Recovery quarantine already exists")?;
        copy.write_all(bytes)?;
        copy.sync_all()?;
        self.parent.sync()?;
        Ok(self.parent.root.join(name))
    }
    pub(crate) fn stamp(&self) -> Result<Option<DataFileStamp>> {
        // Opening revalidates network filesystem attributes before considering a hit.
        let fd = match openat(
            &self.parent.fd,
            self.leaf.as_os_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error).context("opening resolved data file for stamp"),
        };
        let stat = fstat(&fd).context("inspecting opened data file")?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            bail!("resolved data file is not a regular file");
        }
        Ok(Some(DataFileStamp {
            device: stat.st_dev,
            inode: stat.st_ino,
            size: stat.st_size,
            mode: stat.st_mode,
            modified: (stat.st_mtime, stat.st_mtime_nsec),
            changed: (stat.st_ctime, stat.st_ctime_nsec),
        }))
    }

    /// Regular descriptor and length captured before reading.
    pub(crate) fn open_read_snapshot(&self) -> Result<Option<(File, u64)>> {
        let fd = match openat(
            &self.parent.fd,
            self.leaf.as_os_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error).context("opening resolved data file"),
        };
        let stat = fstat(&fd)?;
        if stat.st_mode & nix::libc::S_IFMT != nix::libc::S_IFREG {
            bail!("resolved data file is not a regular file");
        }
        let length = u64::try_from(stat.st_size).context("invalid regular-file length")?;
        Ok(Some((File::from(fd), length)))
    }

    pub(crate) fn read(&self) -> Result<Option<String>> {
        let Some((mut file, _)) = self.open_read_snapshot()? else {
            return Ok(None);
        };
        let mut content = String::new();
        file.read_to_string(&mut content)?;
        Ok(Some(content))
    }

    /// Limits an existing regular file to its owner. A data-file link is followed at
    /// resolution; the resolved leaf is opened without following links, so a later swap to a
    /// link is refused. A dangling link is refused.
    pub(crate) fn restrict_to_owner(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let fd = match openat(
            &self.parent.fd,
            self.leaf.as_os_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) if self._source.is_none() => return Ok(()),
            Err(Errno::ENOENT) => bail!("data file is a dangling symlink"),
            Err(error) => return Err(error).context("opening data file to restrict it"),
        };
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            bail!("data file is not a regular file");
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .context("restricting data file")
    }

    /// Refuse a missing or read-only evidence slot before a destructive operation.
    pub(crate) fn require_writable_existing(&self) -> Result<()> {
        let fd = openat(
            &self.parent.fd,
            self.leaf.as_os_str(),
            OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .context("opening existing writable data file")?;
        let stat = fstat(&fd)?;
        if stat.st_mode & nix::libc::S_IFMT != nix::libc::S_IFREG || stat.st_mode & 0o222 == 0 {
            bail!("resolved data file is not a writable regular file");
        }
        Ok(())
    }

    pub(crate) fn replace(&self, content: &[u8]) -> Result<()> {
        super::storage::replace_anchored_file(
            &self.parent.fd,
            &self.leaf,
            content,
            Mode::from_bits_truncate(0o600),
        )
    }

    /// Remove this resolved regular-file slot without following its name.
    pub(crate) fn remove(&self) -> Result<()> {
        match unlinkat(
            &self.parent.fd,
            self.leaf.as_os_str(),
            UnlinkatFlags::NoRemoveDir,
        ) {
            Ok(()) => Ok(()),
            Err(Errno::ENOENT) => Ok(()),
            Err(error) => Err(error).context("removing resolved data file"),
        }
    }

    pub(crate) fn replace_preserving_permissions(&self, content: &[u8]) -> Result<()> {
        let mode = match fstatat(
            &self.parent.fd,
            self.leaf.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) if stat.st_mode & nix::libc::S_IFMT == nix::libc::S_IFREG => {
                Mode::from_bits_truncate(stat.st_mode)
            }
            Ok(_) => bail!("resolved data file is not a regular file"),
            Err(Errno::ENOENT) => Mode::from_bits_truncate(0o600),
            Err(error) => return Err(error).context("reading resolved data-file permissions"),
        };
        super::storage::replace_anchored_file(&self.parent.fd, &self.leaf, content, mode)
    }

    pub(crate) fn sync_parent(&self) -> Result<()> {
        self.parent.sync()
    }
}

impl AnchoredDir {
    pub(crate) fn bind_file(&self, leaf: &std::ffi::OsStr) -> Result<ResolvedDataFile> {
        if Path::new(leaf).file_name() != Some(leaf) {
            bail!("data file needs a single leaf");
        }
        Ok(ResolvedDataFile {
            parent: Self {
                root: self.root.clone(),
                fd: self.fd.try_clone()?,
            },
            leaf: leaf.to_owned(),
            _source: None,
        })
    }

    pub(crate) fn resolve_file(&self, leaf: &std::ffi::OsStr) -> Result<ResolvedDataFile> {
        if Path::new(leaf).file_name() != Some(leaf) {
            bail!("data file needs a single leaf");
        }
        ResolvedDataFile::resolve(
            Self {
                root: self.root.clone(),
                fd: self.fd.try_clone()?,
            },
            leaf.to_owned(),
        )
    }

    pub(crate) fn same_directory(&self, other: &Self) -> Result<bool> {
        let left = fstat(&self.fd)?;
        let right = fstat(&other.fd)?;
        Ok(left.st_dev == right.st_dev && left.st_ino == right.st_ino)
    }

    pub(crate) fn directory_identity(&self) -> Result<crate::session::DirectoryIdentity> {
        let (dev, ino) = self.identity()?;
        Ok(crate::session::DirectoryIdentity { dev, ino })
    }

    pub(crate) fn open_lock(&self, name: &std::ffi::OsStr) -> Result<(File, PathBuf)> {
        if Path::new(name).file_name() != Some(name) {
            bail!("lock file needs a single leaf");
        }
        let mut retries = 0u8;
        let fd = loop {
            match openat(
                &self.fd,
                name,
                OFlag::O_RDWR
                    | OFlag::O_CREAT
                    | OFlag::O_CLOEXEC
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_NONBLOCK,
                Mode::from_bits_truncate(0o600),
            ) {
                Ok(fd) => break fd,
                // POSIX gives O_CREAT on an open directory descriptor no way
                // to report ENOENT for a non-empty leaf. macOS APFS does so
                // transiently while sibling threads churn creates and renames
                // in the same directory. A deleted anchor keeps failing and
                // the context below still names the sidecar.
                Err(Errno::ENOENT) if retries < 3 => {
                    retries += 1;
                    std::thread::sleep(Duration::from_millis(u64::from(retries)));
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("opening lock sidecar {}", self.root.join(name).display())
                    });
                }
            }
        };
        if fstat(&fd)?.st_mode & nix::libc::S_IFMT != nix::libc::S_IFREG {
            bail!("data-file sidecar is not a regular file");
        }
        Ok((File::from(fd), self.root.join(name)))
    }

    /// Follow ancestors, but never a symlink at the anchor leaf or below it.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::open_with_root_links(path, false, false)
    }

    /// Like `open`, but on Linux a search-only root or parent yields an
    /// `O_PATH` descriptor, which cannot be fsynced.
    pub(crate) fn open_traversal(path: &Path) -> Result<Self> {
        Self::open_with_root_links(path, false, true)
    }

    /// Follow a user-managed profile reference, retaining its pathname for revalidation.
    pub(crate) fn open_reference(path: &Path) -> Result<Self> {
        Self::open_with_root_links(path, true, false)
    }

    fn open_with_root_links(path: &Path, follow_root: bool, traversal: bool) -> Result<Self> {
        let root = path.to_path_buf();
        for component in path.components() {
            if !matches!(
                component,
                Component::RootDir | Component::CurDir | Component::Normal(_)
            ) {
                bail!(
                    "anchored root contains a non-normal component: {}",
                    path.display()
                );
            }
        }
        let resolving = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let acquire = |flags: OFlag, open_fd: &dyn Fn(OFlag) -> nix::Result<OwnedFd>| {
            if traversal {
                open_dir_or_path(flags, open_fd)
            } else {
                open_fd(flags | OFlag::O_RDONLY)
            }
        };
        let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
            // A bare root such as `/` or `.` has no leaf to guard.
            let fd = acquire(resolving, &|flags| open(path, flags, Mode::empty()))
                .with_context(|| format!("opening anchored root {}", root.display()))?;
            return Ok(Self { root, fd });
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let parent_fd = acquire(resolving, &|flags| open(parent, flags, Mode::empty()))
            .with_context(|| format!("opening anchored root parent {}", parent.display()))?;
        let leaf_flags = if follow_root {
            resolving
        } else {
            resolving | OFlag::O_NOFOLLOW
        };
        let fd = acquire(leaf_flags, &|flags| {
            openat(&parent_fd, leaf, flags, Mode::empty())
        })
        .with_context(|| format!("opening anchored root {}", root.display()))?;
        Ok(Self { root, fd })
    }

    pub(crate) fn create(path: &Path) -> Result<Self> {
        match std::fs::create_dir(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", path.display()))
            }
        }
        Self::open(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.root
    }

    pub(crate) fn ensure_dir(&self, relative: &Path) -> Result<PathBuf> {
        self.ensure_dir_fd(relative)?;
        Ok(self.root.join(relative))
    }

    pub(crate) fn child(&self, relative: &Path) -> Result<Self> {
        Ok(Self {
            root: self.root.join(relative),
            fd: self.open_dir(relative)?,
        })
    }

    pub(crate) fn create_child(&self, relative: &Path) -> Result<Self> {
        Ok(Self {
            root: self.root.join(relative),
            fd: self.ensure_dir_fd(relative)?,
        })
    }

    pub(crate) fn identity(&self) -> Result<(libc::dev_t, libc::ino_t)> {
        let stat = fstat(&self.fd)?;
        Ok((stat.st_dev, stat.st_ino))
    }

    pub(crate) fn created(&self) -> Option<std::time::SystemTime> {
        File::from(self.fd.try_clone().ok()?)
            .metadata()
            .ok()?
            .created()
            .ok()
    }

    pub(crate) fn descriptor(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.fd)
    }

    pub(crate) fn require_owned_directory(&self) -> Result<()> {
        let stat = fstat(&self.fd)?;
        anyhow::ensure!(
            stat.st_uid == nix::unistd::geteuid().as_raw() && stat.st_mode & 0o022 == 0,
            "anchored directory is not owned or permits shared writes"
        );
        Ok(())
    }

    pub(crate) fn sync(&self) -> Result<()> {
        #[cfg(test)]
        if FAIL_SYNC_ONCE.with(|path| {
            let mut path = path.borrow_mut();
            if path.as_deref() == Some(self.path()) {
                path.take();
                true
            } else {
                false
            }
        }) {
            bail!("injected anchored directory sync failure");
        }
        nix::unistd::fsync(&self.fd).context("syncing anchored directory")
    }

    fn ensure_dir_fd(&self, relative: &Path) -> Result<OwnedFd> {
        let components = normal_components(relative)?;
        let mut current = Self {
            root: self.root.clone(),
            fd: openat(
                &self.fd,
                ".",
                OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY,
                Mode::empty(),
            )?,
        };
        for component in &components {
            match mkdirat(&current.fd, component.as_os_str(), Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(error) => return Err(error).context("creating anchored directory"),
            }
            let child = openat(
                &current.fd,
                component.as_os_str(),
                OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY,
                Mode::empty(),
            )
            .context("opening anchored directory component")?;
            current.sync()?;
            current.root.push(component);
            current.fd = child;
        }
        Ok(current.fd)
    }

    pub(crate) fn open_regular(&self, relative: &Path, max_bytes: usize) -> Result<Option<File>> {
        let (parent, leaf) = self.open_parent(relative)?;
        let fd = match openat(
            &parent,
            leaf.as_os_str(),
            OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) | Err(Errno::ELOOP) | Err(Errno::ENOTDIR) => return Ok(None),
            Err(error) => return Err(error).context("opening anchored file"),
        };
        let stat = fstat(&fd)?;
        if (stat.st_mode & nix::libc::S_IFMT) != nix::libc::S_IFREG
            || stat.st_size < 0
            || u64::try_from(stat.st_size).unwrap_or(u64::MAX)
                > u64::try_from(max_bytes).unwrap_or(u64::MAX)
        {
            return Ok(None);
        }
        Ok(Some(File::from(fd)))
    }

    pub(crate) fn read_regular(
        &self,
        relative: &Path,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>> {
        let Some(file) = self.open_regular(relative, max_bytes)? else {
            return Ok(None);
        };
        let mut bytes = Vec::with_capacity(max_bytes.min(4096));
        file.take(u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX))
            .read_to_end(&mut bytes)?;
        if bytes.len() > max_bytes {
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    /// Create `relative` for writing, or `None` when an entry is already
    /// there. `O_EXCL | O_NOFOLLOW` so a planted symlink is never followed
    /// and an existing file is never truncated.
    pub(crate) fn create_new_regular(&self, relative: &Path) -> Result<Option<File>> {
        let (parent, leaf) = self.open_parent(relative)?;
        match openat(
            &parent,
            leaf.as_os_str(),
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
            Mode::S_IRUSR | Mode::S_IWUSR,
        ) {
            Ok(fd) => Ok(Some(File::from(fd))),
            Err(Errno::EEXIST) => Ok(None),
            Err(error) => Err(error).context("creating anchored file"),
        }
    }

    /// Open the regular file `relative` with `O_NOFOLLOW` on every component.
    /// A write creates missing parents and the file, then truncates it after
    /// the type check, so a special file is never truncated.
    pub(crate) fn open_file(&self, relative: &Path, write: bool) -> Result<File> {
        let (parent, leaf) = if write {
            self.open_parent_creating(relative)?
        } else {
            self.open_parent(relative)?
        };
        let access = if write {
            OFlag::O_WRONLY | OFlag::O_CREAT
        } else {
            OFlag::O_RDONLY
        };
        let fd = openat(
            &parent,
            leaf.as_os_str(),
            access | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
            Mode::from_bits_truncate(0o666),
        )
        .context("opening anchored file")?;
        if fstat(&fd)?.st_mode & nix::libc::S_IFMT != nix::libc::S_IFREG {
            bail!("anchored path is not a regular file");
        }
        let file = File::from(fd);
        if write {
            file.set_len(0).context("truncating anchored file")?;
        }
        Ok(file)
    }

    pub(crate) fn read_dir(&self, relative: &Path, max_entries: usize) -> Result<Vec<OsString>> {
        self.list_dir(relative, max_entries, false)
    }

    /// Like `read_dir`, but an entry that cannot be read fails the listing.
    pub(crate) fn read_dir_complete(
        &self,
        relative: &Path,
        max_entries: usize,
    ) -> Result<Vec<OsString>> {
        self.list_dir(relative, max_entries, true)
    }

    fn list_dir(
        &self,
        relative: &Path,
        max_entries: usize,
        complete: bool,
    ) -> Result<Vec<OsString>> {
        let fd = self.open_dir(relative)?;
        let mut dir = Dir::from_fd(fd)?;
        let mut names = Vec::with_capacity(max_entries.min(64));
        for entry in dir.iter() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if complete => {
                    return Err(error).context("reading anchored directory entry")
                }
                Err(_) => continue,
            };
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if names.len() == max_entries {
                break;
            }
            names.push(OsString::from_vec(name.to_vec()));
        }
        Ok(names)
    }

    pub(crate) fn regular_modified(
        &self,
        relative: &Path,
    ) -> Result<Option<std::time::SystemTime>> {
        self.modified(relative, false)
    }

    pub(crate) fn directory_modified(
        &self,
        relative: &Path,
    ) -> Result<Option<std::time::SystemTime>> {
        self.modified(relative, true)
    }

    /// What `relative` names: `Some(true)` a regular file, `Some(false)`
    /// something that is not one, `None` nothing at all. `Err` when the
    /// lookup itself could not be made, which callers that treat absence as
    /// evidence must keep distinct from `None`.
    ///
    /// Inspects with `fstatat` rather than opening, so an entry this process
    /// may stat but not read still answers `Some(true)`. A sandbox writes its
    /// files as the container's user, and the host side only needs to know
    /// they are there.
    pub(crate) fn regular_lookup(&self, relative: &Path) -> Result<Option<bool>> {
        let (parent, leaf) = self.open_parent(relative)?;
        match fstatat(&parent, leaf.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(
                (stat.st_mode & nix::libc::S_IFMT) == nix::libc::S_IFREG,
            )),
            Err(Errno::ENOENT) => Ok(None),
            Err(error) => Err(error).context("inspecting anchored file"),
        }
    }

    pub(crate) fn regular_exists(&self, relative: &Path) -> bool {
        matches!(self.regular_lookup(relative), Ok(Some(true)))
    }

    /// Whether two entries are the same file, without following links.
    fn same_file(&self, a: &Path, b: &Path) -> Result<bool> {
        let mut ids = [None, None];
        for (id, path) in ids.iter_mut().zip([a, b]) {
            let (parent, leaf) = self.open_parent(path)?;
            *id = match fstatat(&parent, leaf.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => Some((stat.st_dev, stat.st_ino)),
                Err(Errno::ENOENT) => None,
                Err(error) => return Err(error).context("inspecting anchored file"),
            };
        }
        Ok(ids[0].is_some() && ids[0] == ids[1])
    }

    /// Publish the staging file `from` at `to` and drop the staging name.
    /// `false` means `to` kept its live copy: something was already there
    /// (no `replace`), or it changed after `replace` was observed.
    ///
    /// Makes a file visible only once it is complete, so a process killed
    /// mid-write leaves a staging name rather than a half file under the real
    /// one. Without `replace` this is `linkat`, not `renameat`, because rename
    /// replaces the destination: a writer that created `to` between a caller's
    /// existence check and this call would lose its file.
    /// `renameat2(RENAME_NOREPLACE)` would also answer, but it is Linux-only
    /// and this has to hold on macOS.
    ///
    /// `replace` is the modification time the caller saw on `to`. The old file
    /// is hard-linked to `.aoe-prev` before the rename and unlinked only if it
    /// is still unchanged after it. A change means a writer got in: the carry
    /// is kept at the first free `.aoe-conflict[.N]` and the old file is put back, so no version
    /// is unlinked unseen. A leftover `.aoe-prev` that is
    /// a link to the live file is dropped; any other fails the next replace
    /// rather than being overwritten. A writer that holds
    /// the old file open past the post-check is not covered, nor is one
    /// that replaces `to` by path (rename over it, or unlink and recreate)
    /// between the backup link and the rename.
    pub(crate) fn publish_staged(
        &self,
        from: &Path,
        to: &Path,
        replace: Option<std::time::SystemTime>,
    ) -> Result<bool> {
        let (from_parent, from_leaf) = self.open_parent(from)?;
        let (to_parent, to_leaf) = self.open_parent(to)?;
        if let Some(observed) = replace {
            let prev = with_suffix(to, ".aoe-prev");
            let (prev_parent, prev_leaf) = self.open_parent(&prev)?;
            let mut recovered = false;
            loop {
                match linkat(
                    &to_parent,
                    to_leaf.as_os_str(),
                    &prev_parent,
                    prev_leaf.as_os_str(),
                    AtFlags::empty(),
                ) {
                    Ok(()) => break,
                    // `to` vanished after it was observed: publish as a first copy.
                    Err(Errno::ENOENT) => return self.publish_staged(from, to, None),
                    // A link to the live file is a replace that died before its
                    // rename: nothing was displaced.
                    Err(Errno::EEXIST) if !recovered && self.same_file(to, &prev)? => {
                        self.remove_file(&prev)?;
                        recovered = true;
                    }
                    Err(Errno::EEXIST) => bail!(
                        "an interrupted carry left {} (the live copy it replaced) next to {} \
                         (the carried copy); keep the one you want and delete {}",
                        prev.display(),
                        to.display(),
                        prev.display()
                    ),
                    Err(error) => return Err(error).context("preserving anchored file"),
                }
            }
            if self.regular_modified(&prev)? != Some(observed) {
                self.remove_file(&prev)?;
                self.remove_file(from)?;
                return Ok(false);
            }
            renameat(
                &from_parent,
                from_leaf.as_os_str(),
                &to_parent,
                to_leaf.as_os_str(),
            )
            .context("replacing anchored file")?;
            #[cfg(test)]
            AFTER_REPLACE.with(|hook| hook.borrow().as_ref().map(|hook| hook()));
            if self.regular_modified(&prev)? == Some(observed) {
                self.remove_file(&prev)?;
                return Ok(true);
            }
            let conflict =
                Self::preserve_conflict(&to_parent, to_leaf.as_os_str(), to_leaf.as_os_str())?;
            renameat(
                &prev_parent,
                prev_leaf.as_os_str(),
                &to_parent,
                to_leaf.as_os_str(),
            )
            .context("restoring anchored file")?;
            tracing::warn!(
                target: "session.store",
                destination = %to.display(),
                conflict = %conflict.to_string_lossy(),
                "a writer changed the destination transcript during the carry; kept it \
                 and saved the carried copy beside it"
            );
            return Ok(false);
        }
        let published = match linkat(
            &from_parent,
            from_leaf.as_os_str(),
            &to_parent,
            to_leaf.as_os_str(),
            AtFlags::empty(),
        ) {
            Ok(()) => true,
            Err(Errno::EEXIST) => false,
            Err(error) => return Err(error).context("publishing anchored file"),
        };
        self.remove_file(from)?;
        Ok(published)
    }
    /// Stat one direct child without following a link at its leaf, so a caller
    /// sees the entry the directory holds rather than what it resolves to.
    pub(crate) fn entry_stat(&self, leaf: &Path) -> Result<Option<FileStat>> {
        let components = normal_components(leaf)?;
        let [name] = components.as_slice() else {
            bail!("anchored entry is not a single component");
        };
        match fstatat(&self.fd, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::ENOENT) => Ok(None),
            Err(error) => Err(error).context("inspecting anchored entry"),
        }
    }

    pub(crate) fn rename_child_exclusive(
        &self,
        from: &Path,
        destination: &Self,
        to: &Path,
    ) -> Result<()> {
        let (source, from) = self.open_parent(from)?;
        let (destination, to) = destination.open_parent(to)?;
        crate::process::rename_exclusive(&source, &from, &destination, &to)
            .context("renaming anchored entry without replacement")
    }

    pub(crate) fn remove_empty_dir(&self, relative: &Path) -> Result<()> {
        let (parent, leaf) = self.open_parent(relative)?;
        unlinkat(&parent, leaf.as_os_str(), UnlinkatFlags::RemoveDir)
            .context("removing empty anchored directory")
    }

    pub(crate) fn remove_file(&self, relative: &Path) -> Result<()> {
        let (parent, leaf) = self.open_parent(relative)?;
        match unlinkat(&parent, leaf.as_os_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(error) => Err(error).context("removing anchored file"),
        }
    }

    pub(crate) fn require_current_child(&self, leaf: &Path, child: &Self) -> Result<()> {
        let (device, inode) = child.identity()?;
        let entry = self
            .entry_stat(leaf)?
            .context("anchored directory disappeared")?;
        anyhow::ensure!(
            (entry.st_dev, entry.st_ino) == (device, inode)
                && entry.st_mode & libc::S_IFMT == libc::S_IFDIR,
            "anchored directory changed before removal"
        );
        Ok(())
    }

    pub(crate) fn remove_empty_child(&self, leaf: &Path, child: &Self) -> Result<()> {
        self.require_current_child(leaf, child)?;
        unlinkat(&self.fd, leaf, UnlinkatFlags::RemoveDir)
            .context("removing empty anchored directory")
    }

    /// Publish a complete regular file. A seed never replaces any existing
    /// entry; refresh replaces the leaf, never follows a link at that leaf.
    /// Parent directories must already exist beneath this retained anchor.
    pub(crate) fn publish_file(
        &self,
        relative: &Path,
        reader: &mut impl Read,
        permissions: std::fs::Permissions,
        replace: bool,
        publication: Option<FilePublication<'_>>,
    ) -> Result<bool> {
        let (parent, leaf) = self.open_parent(relative)?;
        let staging = publication
            .as_ref()
            .map_or(&parent, |publication| &publication.staging.fd);
        let stage = FileStage::new(staging, reader)?;
        if let Some(publication) = &publication {
            (publication.validate)()?;
        }
        stage.file.set_permissions(permissions)?;
        stage.file.sync_all()?;
        if replace {
            nix::fcntl::renameat(staging, stage.name.as_os_str(), &parent, leaf.as_os_str())?;
        } else {
            match crate::process::rename_exclusive(
                staging,
                stage.name.as_os_str(),
                &parent,
                leaf.as_os_str(),
            ) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Ok(false)
                }
                Err(error) => return Err(error).context("publishing anchored file seed"),
            }
        }
        if publication.is_some() {
            nix::unistd::fsync(staging)?;
        }
        nix::unistd::fsync(&parent)?;
        Ok(true)
    }

    fn preserve_conflict(parent: &OwnedFd, source: &OsStr, leaf: &OsStr) -> Result<OsString> {
        for attempt in 0..CONFLICT_NAME_ATTEMPTS {
            let mut conflict = leaf.to_os_string();
            conflict.push(match attempt {
                0 => ".aoe-conflict".to_string(),
                n => format!(".aoe-conflict.{n}"),
            });
            match linkat(
                parent,
                source,
                parent,
                conflict.as_os_str(),
                AtFlags::empty(),
            ) {
                Ok(()) => return Ok(conflict),
                Err(Errno::EEXIST) => {}
                Err(error) => return Err(error).context("preserving a conflicting file"),
            }
        }
        bail!("no free name to preserve a conflicting file")
    }

    /// Cache supported devices; probe only scratch entries on a cache miss.
    pub(crate) fn supports_file_exchange(&self) -> Result<bool> {
        #[cfg(test)]
        FILE_EXCHANGE_CHECKS.set(FILE_EXCHANGE_CHECKS.get() + 1);
        self.supports_file_exchange_cached(&FILE_EXCHANGE_DEVICES)
    }

    /// Lock only for lookup and insert: a slow mount's probe must not block other editing requests.
    fn supports_file_exchange_cached(
        &self,
        supported: &parking_lot::Mutex<HashSet<libc::dev_t>>,
    ) -> Result<bool> {
        let device = self.identity()?.0;
        if supported.lock().contains(&device) {
            return Ok(true);
        }
        let mut first = FileStage::new(&self.fd, &mut std::io::empty())?;
        let mut second = FileStage::new(&self.fd, &mut std::io::empty())?;
        #[cfg(test)]
        file_exchange_hook(
            FileExchangePhase::Probe,
            &self.root,
            &self.root.join(&first.name),
        );
        match crate::process::rename_exchange(&self.fd, &first.name, &self.fd, &second.name) {
            Ok(()) => {
                std::mem::swap(&mut first.name, &mut second.name);
                supported.lock().insert(device);
                Ok(true)
            }
            Err(error) if crate::process::exchange_unsupported(&error) => Ok(false),
            Err(error) => Err(error).context("probing atomic file exchange"),
        }
    }

    /// Exchange first, verify the displaced version, and undo only our own publication.
    /// Unverified entries remain reachable, including when a writer races the undo.
    pub(crate) fn exchange_file(
        &self,
        relative: &Path,
        reader: &mut impl Read,
        permissions: std::fs::Permissions,
        check: FileExchange<'_>,
    ) -> Result<FileExchangeResult> {
        let parent = self.child(relative.parent().unwrap_or(Path::new("")))?;
        let leaf = Path::new(relative.file_name().context("file exchange needs a leaf")?);
        #[cfg(test)]
        let target_path = parent.path().join(leaf);
        let mut stage = FileStage::new(&parent.fd, reader)?;
        let staged_path = parent.path().join(&stage.name);
        #[cfg(test)]
        file_exchange_hook(FileExchangePhase::Staged, &target_path, &staged_path);
        (check.validate)()?;
        stage.file.set_permissions(permissions)?;
        stage.file.sync_all()?;
        let staged_stat = fstat(&stage.file)?;
        let staged_version =
            (check.version)(&mut stage.file)?.context("cannot verify staged file")?;
        #[cfg(test)]
        file_exchange_hook(
            FileExchangePhase::BeforeExchange,
            &target_path,
            &staged_path,
        );
        stage.cleanup = false;
        if let Err(error) =
            crate::process::rename_exchange(&parent.fd, &stage.name, &parent.fd, leaf.as_os_str())
        {
            stage.cleanup = parent
                .entry_matches(Path::new(&stage.name), &staged_stat)
                .unwrap_or(false)
                && (check.version)(&mut stage.file).ok().flatten().as_deref()
                    == Some(staged_version.as_str());
            return Err(error).context("exchanging project file");
        }
        let finish = || -> Result<FileExchangeResult> {
            #[cfg(test)]
            file_exchange_hook(FileExchangePhase::AfterExchange, &target_path, &staged_path);
            let displaced_stat = parent.entry_stat(Path::new(&stage.name))?;
            let read_version = |name: &Path| -> Result<Option<String>> {
                match parent.open_regular(name, usize::MAX)? {
                    Some(mut file) => (check.version)(&mut file),
                    None => Ok(None),
                }
            };
            let displaced_matches = read_version(Path::new(&stage.name))
                .ok()
                .flatten()
                .as_deref()
                == Some(check.expected);
            let target_is_ours = parent.entry_matches(leaf, &staged_stat)?;
            let displaced_is_observed = displaced_stat.as_ref().is_some_and(|stat| {
                parent
                    .entry_matches(Path::new(&stage.name), stat)
                    .unwrap_or(false)
            });
            if displaced_matches && target_is_ours && displaced_is_observed {
                parent.remove_file(Path::new(&stage.name))?;
                parent
                    .sync()
                    .context("file was saved, but directory sync failed")?;
                return Ok(FileExchangeResult::Saved);
            }
            if target_is_ours && displaced_is_observed {
                #[cfg(test)]
                file_exchange_hook(FileExchangePhase::BeforeUndo, &target_path, &staged_path);
                let undo = || -> Result<bool> {
                    if !parent.entry_matches(leaf, &staged_stat)? {
                        return Ok(false);
                    }
                    #[cfg(test)]
                    file_exchange_hook(FileExchangePhase::UndoExchange, &target_path, &staged_path);
                    Ok(crate::process::rename_exchange(
                        &parent.fd,
                        &stage.name,
                        &parent.fd,
                        leaf.as_os_str(),
                    )
                    .is_ok()
                        && parent.entry_matches(Path::new(&stage.name), &staged_stat)?
                        && read_version(Path::new(&stage.name))
                            .ok()
                            .flatten()
                            .as_deref()
                            == Some(staged_version.as_str())
                        && parent.entry_matches(Path::new(&stage.name), &staged_stat)?)
                };
                if undo()? {
                    parent.remove_file(Path::new(&stage.name))?;
                    parent
                        .sync()
                        .context("file was restored, but directory sync failed")?;
                    return Ok(FileExchangeResult::Conflict { preserved: None });
                }
            }
            let preserved =
                Self::preserve_conflict(&parent.fd, stage.name.as_os_str(), leaf.as_os_str())
                    .with_context(|| {
                        format!("displaced file remains at {}", staged_path.display())
                    })?;
            parent.sync().with_context(|| {
                format!(
                    "conflicting file remains at {}",
                    parent.path().join(&preserved).display()
                )
            })?;
            Ok(FileExchangeResult::Conflict {
                preserved: Some(parent.path().join(preserved)),
            })
        };
        finish().map_err(|error| FileExchangeUncertain(error).into())
    }

    fn entry_matches(&self, leaf: &Path, expected: &FileStat) -> Result<bool> {
        Ok(self
            .entry_stat(leaf)?
            .is_some_and(|actual| same_inode(&actual, expected)))
    }

    /// The fully built stage remains available when another writer wins.
    pub(crate) fn publish_directory(
        &self,
        source: &AnchoredDir,
        stage: &Path,
        destination: &Path,
    ) -> Result<bool> {
        let (source_parent, source_leaf) = source.open_parent(stage)?;
        let (target_parent, target_leaf) = self.open_parent(destination)?;
        match crate::process::rename_exclusive(
            &source_parent,
            source_leaf.as_os_str(),
            &target_parent,
            target_leaf.as_os_str(),
        ) {
            Ok(()) => {
                nix::unistd::fsync(&source_parent)?;
                nix::unistd::fsync(&target_parent)?;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error).context("publishing anchored directory stage"),
        }
    }

    pub(crate) fn create_symlink(&self, relative: &Path, target: &Path) -> Result<bool> {
        let (parent, leaf) = self.open_parent(relative)?;
        match nix::unistd::symlinkat(target, &parent, leaf.as_os_str()) {
            Ok(()) => {
                nix::unistd::fsync(&parent)?;
                Ok(true)
            }
            Err(Errno::EEXIST) => Ok(false),
            Err(error) => Err(error).context("creating anchored seed link"),
        }
    }

    pub(crate) fn read_link(&self, relative: &Path) -> Result<Option<PathBuf>> {
        let (parent, leaf) = self.open_parent(relative)?;
        match nix::fcntl::readlinkat(&parent, leaf.as_os_str()) {
            Ok(target) => Ok(Some(target.into())),
            Err(Errno::ENOENT | Errno::EINVAL) => Ok(None),
            Err(error) => Err(error).context("reading anchored link"),
        }
    }

    /// Remove only a caller-owned staging tree, without following its links.
    pub(crate) fn remove_staged_dir(&self, relative: &Path) -> Result<()> {
        let (parent, leaf) = self.open_parent(relative)?;
        let child = match self.child(relative) {
            Ok(child) => child,
            Err(error) if missing_or_hostile(&error) => return self.remove_file(relative),
            Err(error) => return Err(error),
        };
        child.remove_contents()?;
        unlinkat(&parent, leaf.as_os_str(), UnlinkatFlags::RemoveDir)
            .context("removing anchored staging directory")
    }

    /// Empty the pinned directory, never reopening its replaceable root path.
    pub(crate) fn remove_contents(&self) -> Result<()> {
        for name in self.read_dir(Path::new(""), usize::MAX)? {
            let path = Path::new(&name);
            match self.child(path) {
                Ok(child) => {
                    child.remove_contents()?;
                    unlinkat(&self.fd, name.as_os_str(), UnlinkatFlags::RemoveDir)
                        .context("removing emptied anchored child")?;
                }
                Err(error) if missing_or_hostile(&error) => self.remove_file(path)?,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn modified(&self, relative: &Path, directory: bool) -> Result<Option<std::time::SystemTime>> {
        let fd = if directory {
            match self.open_dir(relative) {
                Ok(fd) => fd,
                Err(error) if missing_or_hostile(&error) => return Ok(None),
                Err(error) => return Err(error),
            }
        } else {
            let Some(file) = self.open_regular(relative, usize::MAX)? else {
                return Ok(None);
            };
            file.into()
        };
        let stat = fstat(&fd)?;
        let seconds = u64::try_from(stat.st_mtime).unwrap_or(0);
        let nanos = u32::try_from(stat.st_mtime_nsec)
            .unwrap_or(0)
            .min(999_999_999);
        Ok(Some(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::new(seconds, nanos),
        ))
    }

    fn open_dir(&self, relative: &Path) -> Result<OwnedFd> {
        let mut current = openat(
            &self.fd,
            ".",
            OFlag::O_DIRECTORY
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC
                | OFlag::O_RDONLY
                | OFlag::O_NONBLOCK,
            Mode::empty(),
        )?;
        for component in normal_components(relative)? {
            current = openat(
                &current,
                component.as_os_str(),
                OFlag::O_DIRECTORY
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC
                    | OFlag::O_RDONLY
                    | OFlag::O_NONBLOCK,
                Mode::empty(),
            )
            .context("opening anchored directory component")?;
        }
        Ok(current)
    }

    fn open_parent_creating(&self, relative: &Path) -> Result<(OwnedFd, std::ffi::OsString)> {
        let mut components = normal_components(relative)?;
        let Some(leaf) = components.pop() else {
            bail!("anchored file path has no leaf");
        };
        let mut current = openat_dir(&self.fd, ".")?;
        for component in components {
            match mkdirat(&current, component.as_os_str(), Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(error) => return Err(error).context("creating anchored directory"),
            }
            current = openat_dir(&current, component.as_os_str())
                .context("opening anchored parent component")?;
        }
        Ok((current, leaf))
    }

    fn open_parent(&self, relative: &Path) -> Result<(OwnedFd, std::ffi::OsString)> {
        let mut components = normal_components(relative)?;
        let Some(leaf) = components.pop() else {
            bail!("anchored file path has no leaf");
        };
        let mut current = openat_dir(&self.fd, ".")?;
        for component in components {
            current = openat_dir(&current, component.as_os_str())
                .context("opening anchored parent component")?;
        }
        Ok((current, leaf))
    }
}

/// Open a directory without following a symlink. On Linux a search-only
/// directory (mode 0o100) rejects `O_RDONLY`, so fall back to `O_PATH`, which
/// still works as a dirfd for `openat` and `mkdirat`.
fn openat_dir<P: ?Sized + nix::NixPath>(dir: &OwnedFd, name: &P) -> nix::Result<OwnedFd> {
    let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    open_dir_or_path(flags, &|flags| openat(dir, name, flags, Mode::empty()))
}

fn open_dir_or_path(
    flags: OFlag,
    open_fd: &dyn Fn(OFlag) -> nix::Result<OwnedFd>,
) -> nix::Result<OwnedFd> {
    match open_fd(flags | OFlag::O_RDONLY) {
        #[cfg(target_os = "linux")]
        Err(Errno::EACCES) => open_fd(flags | OFlag::O_PATH),
        result => result,
    }
}

fn missing_or_hostile(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<Errno>()
        .is_some_and(|errno| matches!(*errno, Errno::ENOENT | Errno::ELOOP | Errno::ENOTDIR))
}

fn normal_components(path: &Path) -> Result<Vec<std::ffi::OsString>> {
    let mut result = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => result.push(value.to_os_string()),
            _ => bail!("anchored path contains a non-normal component"),
        }
    }
    Ok(result)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn open_file_descends_through_a_search_only_directory() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            return; // Root bypasses the permissions exercised below.
        }
        let temporary = tempfile::tempdir().unwrap();
        let dir = temporary.path().join("a");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), b"hello").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o100)).unwrap();
        let root = AnchoredDir::open(temporary.path()).unwrap();
        let result = root.open_file(Path::new("a/f.txt"), false);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut contents = String::new();
        result.unwrap().read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "hello");
    }

    #[test]
    fn data_file_stamp_requires_a_fresh_readable_open() {
        if nix::unistd::geteuid().is_root() {
            return; // Root bypasses the permissions exercised below.
        }
        use std::os::unix::fs::PermissionsExt;
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("sessions.json");
        std::fs::write(&path, b"not parsed by a stamp").unwrap();
        let resolved = ResolvedDataFile::open(&path).unwrap();
        assert!(resolved.stamp().unwrap().is_some());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o0)).unwrap();
        let result = resolved.stamp();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            result.is_err(),
            "a stat-only lookup bypasses close-to-open revalidation"
        );
        assert!(resolved.stamp().unwrap().is_some());
    }

    #[test]
    fn file_exchange_support_caches_only_successes_across_directories_on_a_device() {
        let _hooks = ResetExchangeHooks;
        let temporary = tempfile::tempdir().unwrap();
        let root = AnchoredDir::open(temporary.path()).unwrap();
        std::fs::create_dir(temporary.path().join("other")).unwrap();
        let other = root.child(Path::new("other")).unwrap();
        for errno in [libc::EINVAL, libc::EOPNOTSUPP, libc::ENOSYS, libc::EIO] {
            let supported = parking_lot::Mutex::default();
            crate::process::EXCHANGE_ERROR.set(Some(errno));
            let result = root.supports_file_exchange_cached(&supported);
            if errno == libc::EIO {
                assert!(result.is_err());
            } else {
                assert!(!result.unwrap());
            }
            crate::process::EXCHANGE_ERROR.set(Some(libc::EIO));
            assert!(root.supports_file_exchange_cached(&supported).is_err());
            crate::process::EXCHANGE_ERROR.set(None);
            assert!(root.supports_file_exchange_cached(&supported).unwrap());
            crate::process::EXCHANGE_ERROR.set(Some(libc::EIO));
            assert!(other.supports_file_exchange_cached(&supported).unwrap());
            assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 1);
            assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn file_exchange_probe_runs_without_holding_the_cache_lock() {
        use std::cell::Cell;
        use std::rc::Rc;

        let _hooks = ResetExchangeHooks;
        let temporary = tempfile::tempdir().unwrap();
        let root = AnchoredDir::open(temporary.path()).unwrap();
        let supported = Rc::new(parking_lot::Mutex::default());
        let probes = Rc::new(Cell::new(0));
        let (observed_lock, observed_probes) = (supported.clone(), probes.clone());
        FILE_EXCHANGE_HOOK.set(Some(Box::new(move |phase, _, _| {
            assert_eq!(phase, FileExchangePhase::Probe);
            assert!(observed_lock.try_lock().is_some());
            observed_probes.set(observed_probes.get() + 1);
        })));
        assert!(root.supports_file_exchange_cached(&supported).unwrap());
        assert_eq!(probes.get(), 1);
    }

    #[test]
    fn failed_exchange_retains_its_error_when_cleanup_cannot_be_verified() {
        use std::cell::Cell;
        use std::os::unix::fs::PermissionsExt;

        for fail_stat in [true, false] {
            let _hooks = ResetExchangeHooks;
            let temporary = tempfile::tempdir().unwrap();
            let root = AnchoredDir::open(temporary.path()).unwrap();
            std::fs::write(temporary.path().join("file"), b"original").unwrap();
            let permissions = std::fs::metadata(temporary.path()).unwrap().permissions();
            FILE_EXCHANGE_HOOK.set(Some(Box::new(move |phase, target, _| {
                if fail_stat && phase == FileExchangePhase::BeforeExchange {
                    std::fs::set_permissions(
                        target.parent().unwrap(),
                        std::fs::Permissions::from_mode(0o000),
                    )
                    .unwrap();
                }
            })));
            let calls = Cell::new(0);
            let version = |_: &mut File| {
                calls.set(calls.get() + 1);
                if !fail_stat && calls.get() == 2 {
                    bail!("cannot read staged version");
                }
                Ok(Some("draft".into()))
            };
            crate::process::EXCHANGE_ERROR.set(Some(libc::EBUSY));
            let result = root.exchange_file(
                Path::new("file"),
                &mut &b"draft"[..],
                std::fs::Permissions::from_mode(0o600),
                FileExchange {
                    validate: &|| Ok(()),
                    version: &version,
                    expected: "original",
                },
            );
            std::fs::set_permissions(temporary.path(), permissions).unwrap();
            let error = result.unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::EBUSY),
                "{error:#}"
            );
            assert_eq!(calls.get(), if fail_stat { 1 } else { 2 });
            assert_eq!(
                std::fs::read(temporary.path().join("file")).unwrap(),
                b"original"
            );
            let entries: Vec<_> = std::fs::read_dir(temporary.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 2);
            let stage = entries
                .iter()
                .find(|entry| entry.file_name().unwrap() != "file")
                .unwrap();
            assert_eq!(std::fs::read(stage).unwrap(), b"draft");
        }
    }

    #[test]
    fn nested_directory_sync_failure_is_retryable() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAIL_SYNC_ONCE.set(None);
            }
        }
        let temporary = tempfile::tempdir().unwrap();
        let root = AnchoredDir::open(temporary.path()).unwrap();
        std::fs::write(temporary.path().join("original"), b"UNCHANGED").unwrap();
        let _reset = Reset;
        for _ in 0..2 {
            FAIL_SYNC_ONCE.set(Some(temporary.path().join("tree")));
            assert!(root.create_child(Path::new("tree/nested/leaf")).is_err());
            assert!(!temporary.path().join("tree/nested/leaf").exists());
            assert_eq!(
                std::fs::read(temporary.path().join("original")).unwrap(),
                b"UNCHANGED"
            );
        }
        FAIL_SYNC_ONCE.set(None);
        let directory = root.create_child(Path::new("tree/nested/leaf")).unwrap();
        assert_eq!(
            directory.identity().unwrap(),
            root.child(Path::new("tree/nested/leaf"))
                .unwrap()
                .identity()
                .unwrap()
        );
    }

    /// The old file is replaced only while untouched; a writer on either
    /// inode, or an interrupted earlier replace, never costs a version.
    #[cfg(unix)]
    #[test]
    fn replace_publish_never_unlinks_an_unseen_version() {
        use std::fs::FileTimes;
        use std::io::Write;
        use std::time::{Duration, SystemTime};

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                AFTER_REPLACE.set(None);
            }
        }
        let _reset = Reset;
        let now = SystemTime::now();
        let stale = now - Duration::from_secs(3600);
        let set_mtime = |path: &Path, at: SystemTime| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(at))
                .unwrap();
        };
        let read = |root: &Path, name: &str| std::fs::read(root.join(name)).ok();
        let (target, staging) = (Path::new("conv.jsonl"), Path::new("conv.jsonl.aoe-carry"));

        // (case, published, target, conflict, prev)
        type Case<'a> = (&'a str, bool, &'a [u8], Option<&'a [u8]>, Option<&'a [u8]>);
        let cases: [Case; 7] = [
            ("untouched", true, b"carry\n", None, None),
            ("changed before", false, b"live\n", None, None),
            (
                "writers during the replace",
                false,
                b"old\nfd\n",
                Some(b"carry\npath\n"),
                None,
            ),
            (
                "earlier conflict",
                false,
                b"old\nfd\n",
                Some(b"earlier\n"),
                None,
            ),
            (
                "interrupted earlier",
                false,
                b"old\n",
                None,
                Some(b"displaced\n"),
            ),
            ("deleted", true, b"carry\n", None, None),
            ("leftover link", true, b"carry\n", None, None),
        ];
        for (case, published, expected, conflict, prev) in cases {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let anchored = AnchoredDir::open(root).unwrap();
            std::fs::write(root.join(target), b"old\n").unwrap();
            set_mtime(&root.join(target), stale);
            let observed = anchored.regular_modified(target).unwrap().unwrap();
            std::fs::write(root.join(staging), b"carry\n").unwrap();
            match case {
                "changed before" => {
                    std::fs::write(root.join(target), b"live\n").unwrap();
                    set_mtime(&root.join(target), now);
                }
                "writers during the replace" | "earlier conflict" => {
                    if case == "earlier conflict" {
                        std::fs::write(root.join("conv.jsonl.aoe-conflict"), b"earlier\n").unwrap();
                    }
                    let held = std::fs::OpenOptions::new()
                        .append(true)
                        .open(root.join(target))
                        .unwrap();
                    let path = root.join(target);
                    AFTER_REPLACE.set(Some(Box::new(move || {
                        (&held).write_all(b"fd\n").unwrap();
                        let mut through_path = std::fs::OpenOptions::new()
                            .append(true)
                            .open(&path)
                            .unwrap();
                        through_path.write_all(b"path\n").unwrap();
                    })));
                }
                "interrupted earlier" => {
                    std::fs::write(root.join("conv.jsonl.aoe-prev"), b"displaced\n").unwrap();
                }
                "deleted" => std::fs::remove_file(root.join(target)).unwrap(),
                "leftover link" => {
                    std::fs::hard_link(root.join(target), root.join("conv.jsonl.aoe-prev"))
                        .unwrap();
                }
                _ => {}
            }

            let result = anchored.publish_staged(staging, target, Some(observed));
            AFTER_REPLACE.set(None);

            assert_eq!(result.is_err(), case == "interrupted earlier", "{case}");
            if let Ok(result) = result {
                assert_eq!(result, published, "{case}");
            }
            assert_eq!(
                read(root, "conv.jsonl").as_deref(),
                Some(expected),
                "{case}"
            );
            assert_eq!(
                read(root, "conv.jsonl.aoe-conflict").as_deref(),
                conflict,
                "{case}"
            );
            assert_eq!(read(root, "conv.jsonl.aoe-prev").as_deref(), prev, "{case}");
            if case == "earlier conflict" {
                assert_eq!(
                    read(root, "conv.jsonl.aoe-conflict.1").as_deref(),
                    Some(&b"carry\npath\n"[..])
                );
            }
            if case != "interrupted earlier" {
                assert!(read(root, "conv.jsonl.aoe-carry").is_none(), "{case}");
            }
        }
    }

    /// A symlinked ancestor of the anchor is normal on macOS, where `/tmp`
    /// and the per-user temp root under `/var` both resolve through one, and
    /// it says nothing about whether the store below the anchor is safe.
    /// Refusing it made every anchored read fail there.
    #[cfg(unix)]
    #[test]
    fn symlinked_ancestors_open_but_a_symlinked_anchor_leaf_does_not() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir_all(real.join("store")).unwrap();
        std::fs::write(real.join("store/id"), b"anchored").unwrap();
        std::os::unix::fs::symlink(&real, temp.path().join("link")).unwrap();
        // The anchor's own leaf still may not be a symlink: that is the swap an
        // attacker controls, unlike the system directories above it.
        for (anchor, id) in [("link/store", Some(&b"anchored"[..])), ("link", None)] {
            let opened = AnchoredDir::open(&temp.path().join(anchor))
                .ok()
                .map(|dir| dir.read_regular(Path::new("id"), 64).unwrap());
            assert_eq!(
                opened.as_ref().map(|read| read.as_deref()),
                id.map(Some),
                "{anchor}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_components_and_bounds_reads() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let anchored = AnchoredDir::open(&root).unwrap();
        anchored.ensure_dir(Path::new("safe")).unwrap();
        std::fs::write(root.join("safe/id"), b"abcd").unwrap();
        assert_eq!(
            anchored.read_regular(Path::new("safe/id"), 4).unwrap(),
            Some(b"abcd".to_vec())
        );
        assert_eq!(
            anchored.read_regular(Path::new("safe/id"), 3).unwrap(),
            None
        );

        symlink(outside.path(), root.join("escape")).unwrap();
        symlink(root.join("safe/id"), root.join("linked-id")).unwrap();
        let pipe = root.join("pipe");
        nix::unistd::mkfifo(&pipe, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        use std::os::unix::fs::OpenOptionsExt;
        let pipe_guard = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&pipe)
            .unwrap();
        assert!(anchored.read_regular(Path::new("escape/id"), 8).is_err());
        assert_eq!(
            anchored.read_regular(Path::new("linked-id"), 8).unwrap(),
            None
        );
        assert_eq!(anchored.read_regular(Path::new("pipe"), 8).unwrap(), None);
        drop(pipe_guard);
        assert!(anchored.ensure_dir(Path::new("escape/child")).is_err());
        assert!(!outside.path().join("child").exists());
    }

    #[test]
    fn rejected_file_stage_is_never_visible_in_the_active_root() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let active_path = directory.path().join("active");
        let private_path = directory.path().join("private");
        std::fs::create_dir(&active_path).unwrap();
        std::fs::create_dir(&private_path).unwrap();
        std::fs::write(active_path.join("config"), b"LOCAL_CONFIG").unwrap();
        let active = AnchoredDir::open(&active_path).unwrap();
        let private = AnchoredDir::open(&private_path).unwrap();
        let reject = || {
            let entries = std::fs::read_dir(&active_path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            assert_eq!(entries, vec![std::ffi::OsString::from("config")]);
            assert_eq!(
                std::fs::read(active_path.join("config")).unwrap(),
                b"LOCAL_CONFIG"
            );
            bail!("source changed before publication")
        };
        assert!(active
            .publish_file(
                Path::new("config"),
                &mut &b"FOREIGN_CONTEXT"[..],
                std::fs::Permissions::from_mode(0o600),
                true,
                Some(FilePublication {
                    staging: &private,
                    validate: &reject
                })
            )
            .is_err());
        assert_eq!(
            std::fs::read(active_path.join("config")).unwrap(),
            b"LOCAL_CONFIG"
        );
        let accept = || Ok(());
        active
            .publish_file(
                Path::new("config"),
                &mut &b"APPROVED_CONFIG"[..],
                std::fs::Permissions::from_mode(0o600),
                true,
                Some(FilePublication {
                    staging: &private,
                    validate: &accept,
                }),
            )
            .unwrap();
        assert_eq!(
            std::fs::read(active_path.join("config")).unwrap(),
            b"APPROVED_CONFIG"
        );
    }
}
