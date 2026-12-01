//! Migration v002: seed the shared sandbox directories from the legacy named
//! Docker volumes that used to hold agent auth. Files already present in a
//! sandbox dir win, so a dir `sync_agent_config` has populated is safe. The
//! volumes are left in place for the user to remove. A missing or stopped
//! Docker skips the import and drops a pending one, as on the first run. A probe that does not answer in time records
//! `PENDING_FILE` instead of blocking startup; [`retry`] repeats the import on
//! later starts up to `STARTUP_RETRIES` timeouts, then only on `aoe migrate`.

use anyhow::{Context, Result};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tracing::{info, warn};

use crate::process::run_with_timeout;

const DOCKER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Holds the number of timed-out probes for an import still owed.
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
    /// Missing binary or failing `docker info`: nothing to import.
    Unavailable,
    TimedOut,
}

/// Probe Docker with `docker info`, bounded by `timeout`.
fn probe_docker(timeout: Duration) -> Docker {
    let mut cmd = Command::new("docker");
    cmd.arg("info").stdin(Stdio::null());
    match run_with_timeout(&mut cmd, timeout) {
        Ok(Some(o)) if o.status.success() => Docker::Running,
        Ok(None) => Docker::TimedOut,
        _ => Docker::Unavailable,
    }
}

/// Check whether a named Docker volume exists.
fn volume_exists(name: &str) -> bool {
    Command::new("docker")
        .args(["volume", "inspect", name])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Find a container image available locally to use for volume extraction.
/// Tries the AOE sandbox image first, then small well-known images, then
/// falls back to whatever is locally available.
fn find_local_image() -> Option<String> {
    let candidates = [
        "ghcr.io/njbrake/aoe-sandbox:latest",
        "alpine",
        "busybox",
        "ubuntu",
    ];

    // Check well-known small images first.
    for candidate in candidates {
        let ok = Command::new("docker")
            .args(["image", "inspect", candidate])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return Some(candidate.to_string());
        }
    }

    // Fall back to any locally available image.
    let output = Command::new("docker")
        .args(["images", "-q", "--format", "{{.Repository}}:{{.Tag}}"])
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .next()
        .filter(|s| !s.is_empty() && !s.contains("<none>"))
        .map(|s| s.to_string())
}

/// Extract contents of a named volume into a temp directory using a locally
/// available image. Returns the temp dir path on success. Caller is responsible
/// for cleaning up the temp dir.
fn extract_volume_to_temp(volume_name: &str, image: &str) -> Result<std::path::PathBuf> {
    let tmp = std::env::temp_dir().join(format!("aoe-migration-{}", volume_name));
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp)?;
    }
    std::fs::create_dir_all(&tmp)?;

    let tmp_str = tmp.to_string_lossy();
    let output = Command::new("docker")
        .args([
            "run",
            "--rm",
            "-v",
            &format!("{}:/vol", volume_name),
            "-v",
            &format!("{}:/host", tmp_str),
            image,
            "sh",
            "-c",
            "cp -a /vol/. /host/",
        ])
        .output()?;

    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "Failed to extract volume {}: {}",
            volume_name,
            stderr.trim()
        );
    }

    Ok(tmp)
}

/// Merge files from src into dest, skipping files that already exist in dest.
/// This preserves any files that sync_agent_config has already placed.
fn merge_into(src: &Path, dest: &Path) -> Result<u32> {
    std::fs::create_dir_all(dest)?;
    let mut count = 0;

    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        let metadata = match std::fs::metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => continue,
        };

        if metadata.is_dir() {
            count += merge_into(&entry.path(), &target)?;
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target)?;
            count += 1;
        }
    }

    Ok(count)
}

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?, DOCKER_PROBE_TIMEOUT)
}

/// Retry an import a slow Docker deferred. Startup gives up after
/// `STARTUP_RETRIES` timeouts; an `explicit` run (`aoe migrate`) always tries.
pub(super) fn retry(explicit: bool) -> Result<()> {
    retry_in(
        &crate::session::get_app_dir()?,
        explicit,
        DOCKER_PROBE_TIMEOUT,
    )
}

fn retry_in(app_dir: &Path, explicit: bool, probe_timeout: Duration) -> Result<()> {
    let Some(attempts) = pending_attempts(app_dir)? else {
        return Ok(());
    };
    if !explicit && attempts >= STARTUP_RETRIES {
        warn!(
            target: "migrations",
            "The legacy Docker volume import timed out {attempts} times; run `aoe migrate` to retry it"
        );
        return Ok(());
    }
    run_in(app_dir, probe_timeout)
}

fn pending_attempts(app_dir: &Path) -> Result<Option<u32>> {
    let path = app_dir.join(PENDING_FILE);
    match std::fs::read_to_string(&path) {
        Ok(content) => Ok(Some(content.trim().parse().unwrap_or(0))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn run_in(app_dir: &Path, probe_timeout: Duration) -> Result<()> {
    let pending = app_dir.join(PENDING_FILE);
    match probe_docker(probe_timeout) {
        Docker::TimedOut => {
            let attempts = pending_attempts(app_dir)?.unwrap_or(0) + 1;
            crate::session::atomic_write(&pending, attempts.to_string().as_bytes())?;
            warn!(
                target: "migrations",
                "Deferred the legacy volume import: `docker info` did not answer within {probe_timeout:?}; a later start retries it"
            );
            return Ok(());
        }
        Docker::Unavailable => info!("Docker not available, skipping volume migration"),
        Docker::Running => import()?,
    }
    match std::fs::remove_file(&pending) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("Failed to remove {}", pending.display()))
        }
        _ => Ok(()),
    }
}

fn import() -> Result<()> {
    let Some(home) = dirs::home_dir() else {
        info!("Cannot determine home directory, skipping volume migration");
        return Ok(());
    };

    // Find a locally available image to use for extraction. Avoids pulling
    // images (which can fail if Docker's credential helper has keychain issues).
    let image = match find_local_image() {
        Some(img) => {
            info!("Using local image '{}' for volume extraction", img);
            img
        }
        None => {
            // Try pulling alpine as a last resort, with a timeout so we don't hang
            // on slow/absent networks.
            info!("No local images found, attempting to pull alpine (15s timeout)");
            let mut pull = Command::new("docker");
            pull.args(["pull", "alpine"]).stdin(Stdio::null());
            let pull = run_with_timeout(&mut pull, Duration::from_secs(15));
            match pull {
                Ok(Some(out)) if out.status.success() => "alpine".to_string(),
                _ => {
                    tracing::warn!(target: "migrations",
                        "No container images available for volume migration. \
                         Run 'docker pull alpine' manually and restart to retry."
                    );
                    return Ok(());
                }
            }
        }
    };

    for migration in VOLUME_MIGRATIONS {
        if !volume_exists(migration.volume_name) {
            continue;
        }

        let sandbox_dir = home.join(migration.sandbox_rel);

        info!(
            "Merging data from named volume {} into {}",
            migration.volume_name,
            sandbox_dir.display()
        );

        // Extract to a temp dir first, then merge only missing files.
        let tmp = match extract_volume_to_temp(migration.volume_name, &image) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(target: "migrations", "Failed to extract volume {}: {}", migration.volume_name, e);
                continue;
            }
        };

        match merge_into(&tmp, &sandbox_dir) {
            Ok(n) => {
                info!(
                    "Merged {} new file(s) from volume {} into {}",
                    n,
                    migration.volume_name,
                    sandbox_dir.display()
                );
            }
            Err(e) => {
                tracing::warn!(target: "migrations",
                    "Failed to merge files from volume {}: {}",
                    migration.volume_name,
                    e
                );
            }
        }

        // Clean up temp dir.
        if let Err(e) = std::fs::remove_dir_all(&tmp) {
            tracing::debug!(target: "migrations", "Failed to clean up temp dir {}: {}", tmp.display(), e);
        }
    }

    Ok(())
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

        let count = merge_into(src.path(), dest.path()).unwrap();

        assert_eq!(count, 2);
        let read = |p: &str| std::fs::read_to_string(dest.path().join(p)).unwrap();
        assert_eq!(read("new.txt"), "src new");
        assert_eq!(read("a/b/deep.txt"), "src deep");
        assert_eq!(read("both.txt"), "dest both");
        assert_eq!(merge_into(src.path(), dest.path()).unwrap(), 0);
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

    fn marker(app: &Path) -> Option<String> {
        std::fs::read_to_string(app.join(PENDING_FILE)).ok()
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
        run_in(app.path(), Duration::from_secs(2)).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(10), "run took {elapsed:?}");
        assert!(started.exists(), "the fake docker never ran");
        assert!(!finished.exists(), "run waited for the fake docker");
        assert_eq!(marker(app.path()).as_deref(), Some("1"));

        retry_in(app.path(), false, Duration::from_secs(2)).unwrap();
        assert_eq!(marker(app.path()).as_deref(), Some("2"));
        drop(guard);

        // `docker info` answers, no volume exists, and alpine is local.
        let (_bin, _guard) = fake_docker(
            "case \"$1\" in info) exit 0;; image) [ \"$3\" = alpine ];; *) exit 1;; esac",
        );
        retry_in(app.path(), false, Duration::from_secs(5)).unwrap();
        assert_eq!(marker(app.path()), None);
    }

    #[test]
    #[serial]
    fn an_unavailable_docker_skips_the_import_and_drops_a_pending_one() {
        let app = TempDir::new().unwrap();
        let (_bin, _guard) = fake_docker("exit 1");
        run_in(app.path(), Duration::from_secs(5)).unwrap();
        assert_eq!(marker(app.path()), None);

        std::fs::write(app.path().join(PENDING_FILE), "1").unwrap();
        retry_in(app.path(), false, Duration::from_secs(5)).unwrap();
        assert_eq!(marker(app.path()), None);
    }

    #[test]
    #[serial]
    fn startup_retries_need_a_marker_and_stop_at_the_cap() {
        let app = TempDir::new().unwrap();
        let (bin, _guard) = fake_docker("touch \"$(dirname \"$0\")/called\"\nexit 1");
        let called = bin.path().join("called");

        retry_in(app.path(), false, Duration::from_secs(5)).unwrap();
        assert!(!called.exists(), "retried without a marker");

        std::fs::write(app.path().join(PENDING_FILE), STARTUP_RETRIES.to_string()).unwrap();
        retry_in(app.path(), false, Duration::from_secs(5)).unwrap();
        assert!(!called.exists(), "startup retried past the cap");
        assert_eq!(marker(app.path()), Some(STARTUP_RETRIES.to_string()));

        retry_in(app.path(), true, Duration::from_secs(5)).unwrap();
        assert!(called.exists(), "`aoe migrate` did not retry");
        assert_eq!(marker(app.path()), None);
    }
}
