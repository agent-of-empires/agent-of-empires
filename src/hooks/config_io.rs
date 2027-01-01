//! Locked, symlink-aware reads and writes of agent config files.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fs2::FileExt as _;
use serde_json::{Map, Value};

/// How a config write treats a symlink on its path.
///
/// `Follow` is for the user's own host config, where a dotfiles link must
/// survive (#2784, #3186). `Never` is for a directory bind-mounted into a
/// container, where a link is an attempt to redirect the write onto a host file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SymlinkPolicy {
    Follow,
    Never,
}

impl SymlinkPolicy {
    /// A sandbox config lives in a directory the container can write.
    pub(super) fn for_target(target: super::HookInstallTarget) -> Self {
        match target {
            super::HookInstallTarget::Host => Self::Follow,
            super::HookInstallTarget::Sandbox => Self::Never,
        }
    }

    /// The content to merge into, or `None` when absent. Under `Never` anything
    /// but a regular file reads as absent, checked and read on one `O_NOFOLLOW` fd.
    pub(crate) fn read(self, path: &Path) -> Result<Option<String>> {
        match self {
            Self::Follow => match std::fs::read_to_string(path) {
                Ok(content) => Ok(Some(content)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
            },
            Self::Never => {
                let (dir, name) = split_in_bind(path)?;
                crate::session::read_file_no_follow(dir, Path::new(name))
            }
        }
    }

    pub(super) fn write(self, path: &Path, content: &[u8]) -> Result<()> {
        match self {
            Self::Follow => write_file(path, content),
            Self::Never => {
                let (dir, name) = split_in_bind(path)?;
                crate::session::replace_file_no_follow(dir, Path::new(name), content)
            }
        }
    }

    /// Resolving the chain keeps two writers to one dotfile target on one lock;
    /// under `Never` resolving would move the lock outside the bind.
    pub(super) fn lock_path(self, path: &Path) -> Result<PathBuf> {
        match self {
            Self::Follow => crate::session::resolve_symlink_chain(path),
            Self::Never => Ok(path.to_path_buf()),
        }
    }
}

/// The bind root is the directory AoE owns and the file sits directly in it.
fn split_in_bind(path: &Path) -> Result<(&Path, &std::ffi::OsStr)> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no parent", path.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{} has no file name", path.display()))?;
    Ok((dir, name))
}

/// Creates the parent directory, then atomically replaces the file.
pub(super) fn write_file(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::session::atomic_write(path, content)
}

pub(super) fn write_json(path: &Path, value: &Value) -> Result<()> {
    write_file(path, serde_json::to_string_pretty(value)?.as_bytes())
}

/// Where a write to `path` lands: a symlink chain is followed even when it dangles,
/// then the nearest existing ancestor is resolved, so an alias of a directory or of
/// a file not created yet is seen before the installer creates it.
pub(super) fn resolved(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..crate::session::MAX_SYMLINK_HOPS {
        let is_link = std::fs::symlink_metadata(&current)
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        let Some(link) = is_link.then(|| std::fs::read_link(&current).ok()).flatten() else {
            break;
        };
        current = current.parent().map_or(link.clone(), |dir| dir.join(&link));
    }
    // Existing components are resolved one by one; the ones that do not exist yet are
    // kept aside, and a `..` cancels the last of them, as `create_dir_all` would create
    // it and step back. A `..` with none left steps out of the resolved ancestor.
    let mut existing = PathBuf::new();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    for component in current.components() {
        match component {
            std::path::Component::Normal(name) if missing.is_empty() => {
                let next = existing.join(name);
                existing = if std::fs::symlink_metadata(&next).is_err() {
                    missing.push(name.to_owned());
                    existing
                } else {
                    std::fs::canonicalize(&next).unwrap_or(next)
                };
            }
            std::path::Component::Normal(name) => missing.push(name.to_owned()),
            std::path::Component::ParentDir => {
                if missing.pop().is_none() {
                    existing.pop();
                }
            }
            std::path::Component::CurDir => {}
            root => existing.push(root),
        }
    }
    existing.extend(missing);
    existing
}

/// Whether writes to `a` and `b` land in one file. Case never tells them apart: on a volume
/// that ignores it, a component that does not exist yet keeps the spelling it was given.
pub(super) fn same_destination(a: &Path, b: &Path) -> bool {
    resolved(a)
        .as_os_str()
        .eq_ignore_ascii_case(resolved(b).as_os_str())
}

/// Parses a JSON config, treating malformed content as empty so a torn file
/// cannot block a launch.
pub(super) fn parse_json_or_empty(content: Option<String>, path: &Path) -> Value {
    let Some(content) = content else {
        return serde_json::json!({});
    };
    serde_json::from_str(&content).unwrap_or_else(|e| {
        tracing::warn!(target: "hooks.install", "Failed to parse {}: {}", path.display(), e);
        serde_json::json!({})
    })
}

/// The object at `key`, replacing a missing or non-object value.
pub(super) fn object_at<'a>(
    map: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    let value = map.entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value.as_object_mut().expect("ensured object above")
}

pub(super) fn log_unchanged(path: &Path) {
    tracing::debug!(target: "hooks.install",
        "AoE hooks in {} already up to date; skipping write", path.display());
}

pub(super) fn log_installed(path: &Path) {
    tracing::info!(target: "hooks.install", "Installed AoE hooks in {}", path.display());
}

pub(super) fn log_removed(path: &Path) {
    tracing::info!(target: "hooks.uninstall", "Removed AoE hooks from {}", path.display());
}

pub(super) fn with_config_lock<T>(
    path: &Path,
    lock_extension: &str,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_config_lock_policy(path, lock_extension, SymlinkPolicy::Follow, f)
}

/// Creates the lock file if needed and holds an exclusive `flock` while `f` runs,
/// so concurrent installers cannot interleave a stale read with a write. Under
/// `Never` the lock file is opened `O_NOFOLLOW`, so a planted link fails the write.
pub(crate) fn with_config_lock_policy<T>(
    path: &Path,
    lock_extension: &str,
    policy: SymlinkPolicy,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_config_lock_inner(path, lock_extension, policy, LockOpen::Create, |_| f())
}

/// Runs `f(true)` under the same exclusive lock as [`with_config_lock_policy`],
/// or `f(false)` without a lock if opening it returns `NotFound`. Never creates
/// the parent directory or the lock file. Other errors prevent `f` from running.
pub(crate) fn with_existing_config_lock_policy<T>(
    path: &Path,
    lock_extension: &str,
    policy: SymlinkPolicy,
    f: impl FnOnce(bool) -> Result<T>,
) -> Result<T> {
    with_config_lock_inner(path, lock_extension, policy, LockOpen::Existing, f)
}

enum LockOpen {
    Create,
    Existing,
}

fn with_config_lock_inner<T>(
    path: &Path,
    lock_extension: &str,
    policy: SymlinkPolicy,
    open: LockOpen,
    f: impl FnOnce(bool) -> Result<T>,
) -> Result<T> {
    use std::os::unix::fs::OpenOptionsExt;
    let create = matches!(open, LockOpen::Create);
    if let Some(parent) = path.parent().filter(|_| create) {
        std::fs::create_dir_all(parent)?;
    }
    let lock_path = path.with_extension(lock_extension);
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600);
    if policy == SymlinkPolicy::Never {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let lock_file = match options.open(&lock_path) {
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => {
            return f(false);
        }
        result => {
            result.with_context(|| format!("Failed to open config lock {}", lock_path.display()))?
        }
    };

    lock_file
        .lock_exclusive()
        .with_context(|| format!("Failed to lock config {}", path.display()))?;

    let result = f(true);
    let unlock_result = fs2::FileExt::unlock(&lock_file);
    match (result, unlock_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => {
            Err(error).with_context(|| format!("Failed to unlock {}", lock_path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_config_lock_does_not_create_the_parent_or_lock_file() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("absent");
        let path = dir.join("config.json");
        let lock_path = path.with_extension("lock");
        let inspect = || with_existing_config_lock_policy(&path, "lock", SymlinkPolicy::Never, Ok);

        assert!(!inspect()?);
        assert!(!dir.try_exists()?);

        std::fs::create_dir(&dir)?;
        assert!(!inspect()?);
        assert!(!lock_path.try_exists()?);
        Ok(())
    }

    #[test]
    fn existing_config_lock_holds_the_exclusive_flock_during_the_callback() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("config.json");
        let lock_path = path.with_extension("lock");
        with_config_lock_policy(&path, "lock", SymlinkPolicy::Never, || Ok(()))?;
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)?;

        with_existing_config_lock_policy(&path, "lock", SymlinkPolicy::Never, |locked| {
            assert!(locked);
            // Even another shared lock must contend, proving the callback's lock is exclusive.
            let error = fs2::FileExt::try_lock_shared(&probe).unwrap_err();
            assert_eq!(error.kind(), fs2::lock_contended_error().kind());
            Ok(())
        })?;
        fs2::FileExt::try_lock_exclusive(&probe)?;
        Ok(())
    }

    #[test]
    fn existing_config_lock_rejects_a_symlink_under_no_follow_policy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("config.json");
        let target = tmp.path().join("absent");
        std::os::unix::fs::symlink(&target, path.with_extension("lock"))?;

        let result: Result<()> =
            with_existing_config_lock_policy(&path, "lock", SymlinkPolicy::Never, |_| {
                panic!("a lock symlink must not run the callback");
            });
        assert_ne!(
            result.unwrap_err().downcast::<std::io::Error>()?.kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(!target.try_exists()?);
        Ok(())
    }

    #[test]
    fn sandbox_installers_do_not_write_through_a_planted_link() {
        use crate::hooks::test_support::agent_events;
        use crate::hooks::HookInstallTarget::Sandbox;

        type Install = fn(&Path) -> Result<()>;
        let cases: [(&str, &str, Install); 6] = [
            ("settings.json", "claude", |p| {
                crate::hooks::install_hooks(p, agent_events("claude", &[]), Sandbox)
            }),
            ("hooks.json", "cursor", |p| {
                crate::hooks::install_cursor_hooks_with_events(
                    p,
                    Sandbox,
                    &agent_events("cursor", &[]),
                )
            }),
            ("config.toml", "kimi", |p| {
                crate::hooks::install_kimi_hooks_with_events(p, Sandbox, &agent_events("kimi", &[]))
            }),
            ("aoe-hooks.json", "kiro", |p| {
                crate::hooks::install_kiro_hooks_with_events(p, Sandbox, &agent_events("kiro", &[]))
            }),
            ("config.yaml", "hermes", |p| {
                crate::hooks::install_hermes_hooks_with_events(
                    p,
                    Sandbox,
                    &agent_events("hermes", &[]),
                )
            }),
            (crate::hooks::HERMES_ALLOWLIST_FILE, "hermes", |p| {
                crate::hooks::install_hermes_hooks_with_events(
                    &p.with_file_name("config.yaml"),
                    Sandbox,
                    &agent_events("hermes", &[]),
                )
            }),
        ];
        for (file, agent, install) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let sandbox = tmp.path().join("sandbox");
            std::fs::create_dir_all(&sandbox).unwrap();
            let host_file = tmp.path().join("host-file");
            std::fs::write(&host_file, "HOST_BYTES").unwrap();
            let path = sandbox.join(file);
            std::os::unix::fs::symlink(&host_file, &path).unwrap();

            // The installer may replace the link or reject it; it must not write through it.
            _ = install(&path);

            assert_eq!(
                std::fs::read_to_string(&host_file).unwrap(),
                "HOST_BYTES",
                "{agent} {file}: a link in the sandbox store redirected the write"
            );
        }
    }
}
