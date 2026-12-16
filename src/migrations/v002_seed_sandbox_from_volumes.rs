//! Migration v002: seed the shared sandbox directories from the legacy named
//! Docker volumes that used to hold agent auth. Files already present in a
//! sandbox dir win, so a dir `sync_agent_config` has populated is safe. An
//! import that lands after v027 also seeds each private store, with the root
//! files only, as v027 does.
//! The volumes are left in place for the user to remove.
//!
//! Without a `docker` binary there is nothing to import. A `docker info` that
//! times out, or an import that does not finish within `IMPORT_TIMEOUT` or
//! leaves a volume behind, defers the import to `PENDING_FILE`, which counts
//! attempts; once a marker exists, a failing `docker info` counts as an
//! attempt too. [`retry`] repeats the import on daemon starts until
//! `STARTUP_RETRIES` attempts, then only on `aoe migrate`.

use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::process::run_with_timeout;

const DOCKER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounds every `docker` call of one import attempt together.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(60);
/// Holds the number of failed attempts for an import still owed.
const PENDING_FILE: &str = ".v002_volume_import_pending";
const STARTUP_RETRIES: u32 = 3;

/// Mapping from legacy named volume to the host-relative sandbox directory.
struct VolumeMigration {
    volume_name: &'static str,
    /// Path relative to home where the sandbox dir lives (e.g. ".claude/sandbox").
    sandbox_rel: &'static str,
}

const VOLUME_MIGRATIONS: &[VolumeMigration] = &[
    VolumeMigration {
        volume_name: "aoe-claude-auth",
        sandbox_rel: ".claude/sandbox",
    },
    VolumeMigration {
        volume_name: "aoe-opencode-auth",
        sandbox_rel: ".local/share/opencode/sandbox",
    },
    VolumeMigration {
        volume_name: "aoe-codex-auth",
        sandbox_rel: ".codex/sandbox",
    },
    VolumeMigration {
        volume_name: "aoe-gemini-auth",
        sandbox_rel: ".gemini/sandbox",
    },
    VolumeMigration {
        volume_name: "aoe-vibe-auth",
        sandbox_rel: ".vibe/sandbox",
    },
];

enum Docker {
    Running,
    /// `docker` was not found, could not be run, or `docker info` failed.
    Failed,
    TimedOut,
}

/// Probe Docker with `docker info`, bounded by `timeout`.
fn probe_docker(timeout: Duration) -> Docker {
    let mut cmd = Command::new("docker");
    cmd.arg("info").stdin(Stdio::null());
    match run_with_timeout(&mut cmd, timeout) {
        Ok(Some(o)) if o.status.success() => Docker::Running,
        Ok(Some(_)) => Docker::Failed,
        Ok(None) => Docker::TimedOut,
        Err(_) => Docker::Failed,
    }
}

/// The budget one import attempt shares across its `docker` calls.
struct Deadline {
    at: Instant,
    budget: Duration,
}

impl Deadline {
    fn after(budget: Duration) -> Self {
        Self {
            at: Instant::now() + budget,
            budget,
        }
    }

    /// Run `docker args`, killed once the deadline passes. Any exit status is `Ok`.
    fn docker(&self, args: &[&str]) -> Result<Output> {
        let remaining = self.at.saturating_duration_since(Instant::now());
        let expired = || format!("The import did not finish within {:?}", self.budget);
        if remaining.is_zero() {
            bail!(expired());
        }
        let mut cmd = Command::new("docker");
        cmd.args(args).stdin(Stdio::null());
        run_with_timeout(&mut cmd, remaining)
            .with_context(|| format!("Failed to run `docker {}`", args.join(" ")))?
            .with_context(expired)
    }
}

/// Check whether a named Docker volume exists. Only Docker's "No such volume"
/// confirms absence; any other failure is an error, so the import stays owed.
fn volume_exists(deadline: &Deadline, name: &str) -> Result<bool> {
    let output = deadline.docker(&["volume", "inspect", name])?;
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.to_lowercase().contains("no such volume") {
        return Ok(false);
    }
    bail!("Failed to inspect volume {name}: {}", stderr.trim())
}

/// Find a container image available locally to use for volume extraction.
/// Tries the AOE sandbox image first, then small well-known images, then
/// falls back to whatever is locally available.
fn find_local_image(deadline: &Deadline) -> Result<Option<String>> {
    let candidates = [
        "ghcr.io/njbrake/aoe-sandbox:latest",
        "alpine",
        "busybox",
        "ubuntu",
    ];

    for candidate in candidates {
        if deadline
            .docker(&["image", "inspect", candidate])?
            .status
            .success()
        {
            return Ok(Some(candidate.to_string()));
        }
    }

    let output = deadline.docker(&["images", "-q", "--format", "{{.Repository}}:{{.Tag}}"])?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .next()
        .filter(|s| !s.is_empty() && !s.contains("<none>"))
        .map(|s| s.to_string()))
}

/// Extract contents of a named volume into a temp directory using a locally
/// available image.
fn extract_volume_to_temp(
    deadline: &Deadline,
    volume_name: &str,
    image: &str,
) -> Result<tempfile::TempDir> {
    let tmp = tempfile::Builder::new()
        .prefix(&format!("aoe-migration-{volume_name}-"))
        .tempdir()?;
    let output = deadline.docker(&[
        "run",
        "--rm",
        "-v",
        &format!("{volume_name}:/vol"),
        "-v",
        &format!("{}:/host", tmp.path().to_string_lossy()),
        image,
        "sh",
        "-c",
        "cp -a /vol/. /host/",
    ])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Failed to extract volume {volume_name}: {}", stderr.trim());
    }
    Ok(tmp)
}

/// Write `from` to `target` through a staged file in its directory, renamed
/// into place once complete, so an interrupted copy leaves no partial file.
fn publish_file(
    from: &mut impl std::io::Read,
    permissions: std::fs::Permissions,
    target: &Path,
) -> Result<()> {
    let dir = target.parent().context("target has no parent")?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    std::io::copy(from, &mut staged)?;
    staged.as_file().set_permissions(permissions)?;
    staged.as_file().sync_all()?;
    staged
        .persist(target)
        .with_context(|| format!("Failed to publish {}", target.display()))?;
    Ok(())
}

/// Merge files from src into dest, skipping files that already exist in dest.
/// This preserves any files that sync_agent_config has already placed. An
/// empty file is the mountpoint a store keeps for a shared credential and is
/// filled. Stores are container-writable, so a link in dest is never followed.
/// With `files_only`, as v027 overlays a shared root, directories and links in
/// src are skipped.
fn merge_into(src: &Path, dest: &Path, files_only: bool) -> Result<u32> {
    std::fs::create_dir_all(dest)?;
    let mut count = 0;

    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        let metadata = match if files_only {
            std::fs::symlink_metadata(entry.path())
        } else {
            std::fs::metadata(entry.path())
        } {
            Ok(m) => m,
            Err(_) => continue,
        };
        let existing = std::fs::symlink_metadata(&target).ok();
        if existing
            .as_ref()
            .is_some_and(|m| m.file_type().is_symlink())
        {
            continue;
        }

        if files_only && !metadata.is_file() {
            continue;
        }
        if metadata.is_dir() {
            count += merge_into(&entry.path(), &target, false)?;
        } else if existing.is_none_or(|m| m.is_file() && m.len() == 0) {
            let mut file = std::fs::File::open(entry.path())?;
            publish_file(&mut file, metadata.permissions(), &target)?;
            count += 1;
        }
    }

    Ok(count)
}

pub fn run() -> Result<()> {
    run_in(
        &crate::session::get_app_dir()?,
        DOCKER_PROBE_TIMEOUT,
        IMPORT_TIMEOUT,
    )
}

/// Retry a deferred import. Startup gives up after `STARTUP_RETRIES` attempts
/// and only logs its errors; an `explicit` run (`aoe migrate`) always tries and
/// returns them.
pub(super) fn retry(explicit: bool) -> Result<()> {
    let result = crate::session::get_app_dir()
        .and_then(|app_dir| retry_in(&app_dir, explicit, DOCKER_PROBE_TIMEOUT, IMPORT_TIMEOUT));
    match result {
        Err(error) if !explicit => {
            warn!(target: "migrations", "Retrying the legacy volume import failed: {error:#}");
            Ok(())
        }
        result => result,
    }
}

fn retry_in(
    app_dir: &Path,
    explicit: bool,
    probe_timeout: Duration,
    import_timeout: Duration,
) -> Result<()> {
    let Some(attempts) = pending_attempts(app_dir)? else {
        return Ok(());
    };
    if !explicit && attempts >= STARTUP_RETRIES {
        warn!(
            target: "migrations",
            "The legacy Docker volume import failed {attempts} times; run `aoe migrate` to retry it"
        );
        return Ok(());
    }
    match attempt(app_dir, probe_timeout, import_timeout)? {
        Some(deferral) if explicit => bail!("{deferral}"),
        _ => Ok(()),
    }
}

/// An unreadable count is taken as the cap, so it cannot restart the retries.
fn pending_attempts(app_dir: &Path) -> Result<Option<u32>> {
    let path = app_dir.join(PENDING_FILE);
    match std::fs::read_to_string(&path) {
        Ok(content) => Ok(Some(content.trim().parse().unwrap_or(STARTUP_RETRIES))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn run_in(app_dir: &Path, probe_timeout: Duration, import_timeout: Duration) -> Result<()> {
    attempt(app_dir, probe_timeout, import_timeout).map(drop)
}

/// One import attempt. A deferral is recorded in the marker and returned as a
/// message, so `aoe migrate` can report it.
fn attempt(
    app_dir: &Path,
    probe_timeout: Duration,
    import_timeout: Duration,
) -> Result<Option<String>> {
    let pending = app_dir.join(PENDING_FILE);
    let owed = pending_attempts(app_dir)?;
    let deferred = match probe_docker(probe_timeout) {
        Docker::Running => import(
            dirs::home_dir().as_deref(),
            &Deadline::after(import_timeout),
        )
        .err()
        .map(|error| format!("{error:#}")),
        // Without a marker, a missing or failing docker gives no sign of volumes to import.
        Docker::Failed if owed.is_none() => None,
        Docker::Failed => {
            Some("`docker` was not found, could not be run, or `docker info` failed".to_string())
        }
        Docker::TimedOut => Some(format!(
            "`docker info` did not answer within {probe_timeout:?}"
        )),
    };
    if let Some(reason) = deferred {
        let attempts = owed.unwrap_or(0).saturating_add(1);
        crate::session::atomic_write(&pending, attempts.to_string().as_bytes())?;
        let deferral = format!("Deferred the legacy volume import (attempt {attempts}): {reason}");
        warn!(target: "migrations", "{deferral}");
        return Ok(Some(deferral));
    }
    match std::fs::remove_file(&pending) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("Failed to remove {}", pending.display()))
        }
        _ => Ok(None),
    }
}

/// Import every existing legacy volume. `Err` leaves the import owed: no home
/// to import into, no image to extract with, a volume not merged, or the
/// deadline passed.
fn import(home: Option<&Path>, deadline: &Deadline) -> Result<()> {
    let mut volumes = Vec::new();
    for migration in VOLUME_MIGRATIONS {
        if volume_exists(deadline, migration.volume_name)? {
            volumes.push(migration);
        }
    }
    if volumes.is_empty() {
        return Ok(());
    }
    let Some(home) = home else {
        bail!("Cannot determine the home directory to import the volumes into");
    };

    // Prefer a local image: a pull can fail on Docker's credential helper.
    let image = match find_local_image(deadline)? {
        Some(image) => image,
        None => {
            info!("No local images found, attempting to pull alpine");
            if !deadline.docker(&["pull", "alpine"])?.status.success() {
                bail!("No container image to extract the volumes with; run `docker pull alpine`");
            }
            "alpine".to_string()
        }
    };
    info!("Using image '{}' for volume extraction", image);

    let mut failed = Vec::new();
    for migration in volumes {
        if let Err(error) = import_volume(home, migration, &image, deadline) {
            warn!(target: "migrations", "Failed to import volume {}: {error:#}", migration.volume_name);
            failed.push(migration.volume_name);
        }
    }
    if !failed.is_empty() {
        bail!("Failed to import {}", failed.join(", "));
    }
    Ok(())
}

/// Extract one volume and merge only the files the sandbox dir lacks.
fn import_volume(
    home: &Path,
    migration: &VolumeMigration,
    image: &str,
    deadline: &Deadline,
) -> Result<()> {
    let tmp = extract_volume_to_temp(deadline, migration.volume_name, image)?;
    let sandbox_dir = home.join(migration.sandbox_rel);
    let merged = merge_into(tmp.path(), &sandbox_dir, false)?;
    info!(
        "Merged {} new file(s) from volume {} into {}",
        merged,
        migration.volume_name,
        sandbox_dir.display()
    );
    for store in private_stores(&sandbox_dir)? {
        merge_into(tmp.path(), &store, true)?;
    }
    Ok(())
}

/// The v027 private stores beside a legacy shared store. Sessions moved by
/// v027 mount only these, so an import that lands after it seeds each one.
fn private_stores(sandbox_dir: &Path) -> Result<Vec<std::path::PathBuf>> {
    let Some(root) = sandbox_dir.parent().map(|parent| parent.join("sandbox-v2")) else {
        return Ok(Vec::new());
    };
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", root.display()))
        }
    };
    let mut stores = Vec::new();
    for entry in entries {
        let entry = entry?;
        let is_store = entry.file_type()?.is_dir()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|id| crate::session::validate_instance_id(id).is_ok());
        if is_store {
            stores.push(entry.path());
        }
    }
    Ok(stores)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::session::test_support::EnvGuard;
    use serial_test::serial;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;
    use tempfile::TempDir;

    #[test]
    fn merge_into_copies_recurses_and_keeps_existing() {
        let src = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        std::fs::write(src.path().join("new.txt"), "src new").unwrap();
        std::fs::write(src.path().join("both.txt"), "src both").unwrap();
        std::fs::create_dir_all(src.path().join("a/b")).unwrap();
        std::fs::write(src.path().join("a/b/deep.txt"), "src deep").unwrap();
        std::fs::write(dest.path().join("both.txt"), "dest both").unwrap();

        let count = merge_into(src.path(), dest.path(), false).unwrap();

        assert_eq!(count, 2);
        let read = |p: &str| std::fs::read_to_string(dest.path().join(p)).unwrap();
        assert_eq!(read("new.txt"), "src new");
        assert_eq!(read("a/b/deep.txt"), "src deep");
        assert_eq!(read("both.txt"), "dest both");
        assert_eq!(merge_into(src.path(), dest.path(), false).unwrap(), 0);
    }

    struct FailingReader(bool);

    impl std::io::Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if std::mem::replace(&mut self.0, true) {
                return Err(std::io::Error::other("interrupted"));
            }
            buf[..4].copy_from_slice(b"part");
            Ok(4)
        }
    }

    #[test]
    fn an_interrupted_copy_leaves_no_file_and_a_retry_fills_it() {
        let dest = TempDir::new().unwrap();
        let target = dest.path().join("auth.json");
        let permissions = std::fs::Permissions::from_mode(0o600);

        publish_file(&mut FailingReader(false), permissions.clone(), &target).unwrap_err();
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);

        publish_file(&mut &b"complete"[..], permissions, &target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "complete");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 1);
    }

    /// Puts a fake `docker` running `body` first on PATH.
    fn fake_docker(body: &str) -> (TempDir, EnvGuard) {
        let bin = TempDir::new().unwrap();
        let script = bin.path().join("docker");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin.path().to_path_buf()];
        paths.extend(std::env::split_paths(&old_path));
        let guard = EnvGuard::set(&[("PATH", std::env::join_paths(paths).unwrap())]);
        (bin, guard)
    }

    const TEST_IMPORT: Duration = Duration::from_secs(5);

    fn marker(app: &Path) -> Option<String> {
        std::fs::read_to_string(app.join(PENDING_FILE)).ok()
    }

    /// A fake `docker` steered by files in its own dir: `vols/<name>/` is an
    /// existing volume and its content, `hang-<name>` and `fail-<name>` make
    /// its extraction hang or fail, `no-image` hides alpine, `pull-ok` lets
    /// `docker pull` succeed, and `inspect-error` fails `volume inspect` with
    /// no "No such volume". `HOME` is a fresh dir.
    fn fake_volumes() -> (TempDir, TempDir, EnvGuard) {
        let bin = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let script = bin.path().join("docker");
        std::fs::write(
            &script,
            r#"#!/bin/sh
d=$(dirname "$0")
case "$1" in
info) exit 0;;
volume)
  [ -e "$d/inspect-error" ] && { echo "Cannot connect to the Docker daemon" >&2; exit 1; }
  [ -d "$d/vols/$3" ] || { echo "Error: No such volume: $3" >&2; exit 1; };;
image) [ ! -e "$d/no-image" ] && [ "$3" = alpine ];;
images) exit 0;;
pull) [ -e "$d/pull-ok" ];;
run)
  v=${4%:/vol}
  [ -e "$d/hang-$v" ] && sleep 20
  [ -e "$d/fail-$v" ] && exit 1
  cp -a "$d/vols/$v/." "${6%:/host}/";;
*) exit 1;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin.path().to_path_buf()];
        paths.extend(std::env::split_paths(&old_path));
        let guard = EnvGuard::set(&[
            ("PATH", std::env::join_paths(paths).unwrap()),
            ("HOME", home.path().as_os_str().to_owned()),
        ]);
        (bin, home, guard)
    }

    fn volume(bin: &Path, name: &str, files: &[(&str, &str)]) {
        for (file, content) in files {
            let path = bin.join("vols").join(name).join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
    }

    #[test]
    #[serial]
    fn an_unrunnable_or_missing_docker_keeps_an_owed_import() {
        let app = TempDir::new().unwrap();
        let bin = TempDir::new().unwrap();
        // A directory named `docker` fails to spawn with an error other than NotFound.
        std::fs::create_dir(bin.path().join("docker")).unwrap();
        let _guard = EnvGuard::set(&[("PATH", bin.path().as_os_str().to_owned())]);
        std::fs::write(app.path().join(PENDING_FILE), "1").unwrap();

        run_in(app.path(), TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("2"));

        std::fs::remove_dir(bin.path().join("docker")).unwrap();
        run_in(app.path(), TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("3"));
    }

    #[test]
    #[serial]
    fn volumes_without_a_resolvable_home_stay_owed() {
        let (bin, _home, _guard) = fake_volumes();
        let deadline = Deadline::after(TEST_IMPORT);

        import(None, &deadline).unwrap();

        volume(bin.path(), "aoe-claude-auth", &[("a", "1")]);
        let error = import(None, &deadline).unwrap_err();
        assert!(format!("{error:#}").contains("home directory"), "{error:#}");
    }

    #[test]
    #[serial]
    fn a_stalled_import_returns_at_its_deadline_and_stays_owed() {
        let app = TempDir::new().unwrap();
        let (bin, _home, _guard) = fake_volumes();
        volume(bin.path(), "aoe-claude-auth", &[("a", "1")]);
        std::fs::write(bin.path().join("hang-aoe-claude-auth"), "").unwrap();

        let start = Instant::now();
        run_in(app.path(), TEST_IMPORT, Duration::from_secs(2)).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(10), "run took {elapsed:?}");
        assert_eq!(marker(app.path()).as_deref(), Some("1"));

        retry_in(app.path(), false, TEST_IMPORT, Duration::from_secs(2)).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("2"));
    }

    #[test]
    #[serial]
    fn a_failed_pull_stays_owed_until_an_explicit_retry_imports() {
        let app = TempDir::new().unwrap();
        let (bin, home, _guard) = fake_volumes();
        volume(
            bin.path(),
            "aoe-claude-auth",
            &[(".credentials.json", "token")],
        );
        std::fs::write(bin.path().join("no-image"), "").unwrap();

        run_in(app.path(), TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("1"));

        let error = retry_in(app.path(), true, TEST_IMPORT, TEST_IMPORT).unwrap_err();
        assert!(
            format!("{error:#}").contains("docker pull alpine"),
            "{error:#}"
        );
        assert_eq!(marker(app.path()).as_deref(), Some("2"));

        std::fs::write(bin.path().join("pull-ok"), "").unwrap();
        retry_in(app.path(), true, TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()), None);
        assert_eq!(
            std::fs::read_to_string(home.path().join(".claude/sandbox/.credentials.json")).unwrap(),
            "token"
        );
    }

    #[test]
    #[serial]
    fn a_partial_import_stays_owed_and_a_retry_fills_only_the_gaps() {
        let app = TempDir::new().unwrap();
        let (bin, home, _guard) = fake_volumes();
        volume(
            bin.path(),
            "aoe-claude-auth",
            &[("kept", "volume"), ("new", "volume")],
        );
        volume(bin.path(), "aoe-codex-auth", &[("auth.json", "codex")]);
        let claude = home.path().join(".claude/sandbox");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(claude.join("kept"), "user").unwrap();
        std::fs::write(bin.path().join("fail-aoe-codex-auth"), "").unwrap();

        run_in(app.path(), TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("1"));
        let read = |p: &str| std::fs::read_to_string(home.path().join(p)).ok();
        assert_eq!(read(".claude/sandbox/new").as_deref(), Some("volume"));
        assert_eq!(read(".codex/sandbox/auth.json"), None);

        std::fs::remove_file(bin.path().join("fail-aoe-codex-auth")).unwrap();
        std::fs::write(claude.join("new"), "edited").unwrap();
        retry_in(app.path(), true, TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()), None);
        assert_eq!(read(".claude/sandbox/kept").as_deref(), Some("user"));
        assert_eq!(read(".claude/sandbox/new").as_deref(), Some("edited"));
        assert_eq!(read(".codex/sandbox/auth.json").as_deref(), Some("codex"));
    }

    #[test]
    #[serial]
    fn a_late_import_seeds_each_private_store_without_overwriting() {
        let app = TempDir::new().unwrap();
        let (bin, home, _guard) = fake_volumes();
        volume(
            bin.path(),
            "aoe-claude-auth",
            &[(".credentials.json", "token"), ("kept", "volume")],
        );
        let root = home.path().join(".claude/sandbox-v2");
        let store = root.join("aaaaaaaaaaaaaaaa");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(".credentials.json"), "").unwrap();
        std::fs::write(store.join("kept"), "user").unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();

        run_in(app.path(), TEST_IMPORT, TEST_IMPORT).unwrap();

        assert_eq!(marker(app.path()), None);
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        assert_eq!(read(&store.join(".credentials.json")), "token");
        assert_eq!(read(&store.join("kept")), "user");
        assert_eq!(read(&root.join(".credentials.json")), "{}");
        assert!(!root.join("kept").exists(), "seeded the store root");
    }

    #[test]
    #[serial]
    fn a_late_import_seeds_private_stores_with_root_files_only() {
        let app = TempDir::new().unwrap();
        let (bin, home, _guard) = fake_volumes();
        volume(
            bin.path(),
            "aoe-claude-auth",
            &[
                (".credentials.json", "token"),
                ("history/s1.jsonl", "other"),
            ],
        );
        let root = home.path().join(".claude/sandbox-v2");
        let stores: Vec<_> = ["aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb"]
            .iter()
            .map(|id| root.join(id))
            .collect();
        for store in &stores {
            std::fs::create_dir_all(store).unwrap();
        }

        run_in(app.path(), TEST_IMPORT, TEST_IMPORT).unwrap();

        assert_eq!(marker(app.path()), None);
        for store in &stores {
            assert_eq!(
                std::fs::read_to_string(store.join(".credentials.json")).unwrap(),
                "token"
            );
            assert!(!store.join("history").exists(), "seeded a shared dir");
        }
        let shared = home.path().join(".claude/sandbox");
        assert_eq!(
            std::fs::read_to_string(shared.join("history/s1.jsonl")).unwrap(),
            "other"
        );
    }

    #[test]
    #[serial]
    fn a_failed_volume_inspect_stays_owed_but_an_absent_volume_does_not() {
        let app = TempDir::new().unwrap();
        let (bin, _home, _guard) = fake_volumes();
        volume(bin.path(), "aoe-claude-auth", &[("a", "1")]);
        std::fs::write(bin.path().join("inspect-error"), "").unwrap();

        run_in(app.path(), TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("1"));

        std::fs::remove_file(bin.path().join("inspect-error")).unwrap();
        retry_in(app.path(), true, TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()), None);

        std::fs::write(app.path().join(PENDING_FILE), "1").unwrap();
        std::fs::remove_dir_all(bin.path().join("vols")).unwrap();
        retry_in(app.path(), true, TEST_IMPORT, TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()), None, "absent volumes owe nothing");
    }

    #[test]
    #[serial]
    fn a_timed_out_probe_defers_the_import_to_a_later_start() {
        let app = TempDir::new().unwrap();
        let (bin, guard) = fake_docker(
            "d=$(dirname \"$0\")\ntouch \"$d/started\"\nsleep 20\ntouch \"$d/finished\"",
        );
        let started = bin.path().join("started");
        let finished = bin.path().join("finished");
        let _diag = crate::test_diag::on_panic("docker probe timeout", || {
            format!(
                "started={} finished={} marker={:?}",
                started.exists(),
                finished.exists(),
                marker(app.path())
            )
        });

        let start = Instant::now();
        run_in(app.path(), Duration::from_secs(2), TEST_IMPORT).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(10), "run took {elapsed:?}");
        assert!(started.exists(), "the fake docker never ran");
        assert!(!finished.exists(), "run waited for the fake docker");
        assert_eq!(marker(app.path()).as_deref(), Some("1"));

        retry_in(app.path(), false, Duration::from_secs(2), TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("2"));
        drop(guard);

        // `docker info` answers, no volume exists, and alpine is local.
        let (_bin, _guard) = fake_docker(
            "case \"$1\" in info) exit 0;; image) [ \"$3\" = alpine ];; volume) echo 'Error: No such volume' >&2; exit 1;; *) exit 1;; esac",
        );
        retry_in(app.path(), false, Duration::from_secs(5), TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()), None);
    }

    #[test]
    #[serial]
    fn a_failing_or_missing_docker_counts_once_owed_and_creates_no_marker() {
        let app = TempDir::new().unwrap();
        let (_bin, guard) = fake_docker("exit 1");
        run_in(app.path(), Duration::from_secs(5), TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()), None, "nothing owed, nothing deferred");

        std::fs::write(app.path().join(PENDING_FILE), "1").unwrap();
        retry_in(app.path(), false, Duration::from_secs(5), TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("2"));
        drop(guard);

        let empty = TempDir::new().unwrap();
        let _path = EnvGuard::set(&[("PATH", empty.path())]);
        retry_in(app.path(), false, Duration::from_secs(5), TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("3"));

        std::fs::remove_file(app.path().join(PENDING_FILE)).unwrap();
        run_in(app.path(), Duration::from_secs(5), TEST_IMPORT).unwrap();
        assert_eq!(marker(app.path()), None, "missing docker, nothing owed");
    }

    #[test]
    #[serial]
    fn startup_retries_need_a_marker_and_stop_at_the_cap() {
        let app = TempDir::new().unwrap();
        let (bin, _guard) = fake_docker("touch \"$(dirname \"$0\")/called\"\nexit 1");
        let called = bin.path().join("called");

        retry_in(app.path(), false, Duration::from_secs(5), TEST_IMPORT).unwrap();
        assert!(!called.exists(), "retried without a marker");

        for capped in [STARTUP_RETRIES.to_string(), "garbage".to_string()] {
            std::fs::write(app.path().join(PENDING_FILE), &capped).unwrap();
            retry_in(app.path(), false, Duration::from_secs(5), TEST_IMPORT).unwrap();
            assert!(
                !called.exists(),
                "startup retried past the cap at {capped:?}"
            );
            assert_eq!(marker(app.path()), Some(capped));
        }

        let error = retry_in(app.path(), true, Duration::from_secs(5), TEST_IMPORT).unwrap_err();
        assert!(format!("{error:#}").contains("Deferred"), "{error:#}");
        assert!(called.exists(), "`aoe migrate` did not retry");
        assert_eq!(marker(app.path()), Some((STARTUP_RETRIES + 1).to_string()));
    }

    #[test]
    #[serial]
    fn only_aoe_migrate_surfaces_a_retry_error() {
        let home = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(app.join(PENDING_FILE)).unwrap();

        retry(false).unwrap();
        assert!(retry(true).is_err());
    }

    #[test]
    #[serial]
    fn only_a_runner_holding_serve_lock_retries_at_startup() {
        let home = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app).unwrap();
        crate::migrations::set_version(crate::migrations::CURRENT_VERSION).unwrap();
        std::fs::write(app.join(PENDING_FILE), "1").unwrap();
        let (bin, _guard) =
            fake_docker("[ \"$1\" = info ] && touch \"$(dirname \"$0\")/called\"\nexit 1");
        let called = bin.path().join("called");

        crate::migrations::run_migrations().unwrap();
        assert!(!called.exists(), "a lock-free start probed docker");
        assert_eq!(marker(&app).as_deref(), Some("1"));

        let transaction =
            crate::daemon::lifecycle::Transaction::acquire_blocking_for(Duration::from_secs(1))
                .unwrap();
        let serve = crate::daemon::serve_lock::try_lock_serve()
            .unwrap()
            .unwrap();
        crate::migrations::run_migrations_under_exclusion(None, false, &transaction, &serve)
            .unwrap();
        assert!(called.exists(), "a daemon start did not retry");
        assert_eq!(marker(&app).as_deref(), Some("2"));
    }
}
